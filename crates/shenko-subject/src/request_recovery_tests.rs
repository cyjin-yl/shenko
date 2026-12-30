//! Durable crash-window fixtures, not provider/model or physical-crash proof.
use super::{SubjectLoopState, admit_web_event, chat_body, execute_step, fixture, message, state};
use shenko_broker::{
    broker::{Broker, InferenceReceiptSink},
    local_provider::LocalModelProvider,
    request::*,
};
use shenko_store::{
    Store,
    subject_request::{SubjectRequestAttempt, SubjectRequestState},
};
use shenko_types::{commit::CommitRef, ids::*, object::Digest, subject::*};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_util::sync::CancellationToken;

fn broker() -> (Broker, shenko_broker::broker::BrokerHandle) {
    Broker::with_local_provider(
        LocalModelProvider::new("http://127.0.0.1:1".into(), "recovery-fixture".into()),
        1,
    )
    .unwrap()
}

async fn arm(subject: &mut SubjectLoopState) -> SubjectRequestAttempt {
    let cancel = CancellationToken::new();
    cancel.cancel();
    execute_step(1, &[], subject, &cancel).await.unwrap();
    let input = super::super::frozen_input(&subject.store, &subject.step).unwrap();
    let attempt = SubjectRequestAttempt {
        schema_version: 1,
        request_id: input.request_id,
        attempt_id: EntityId::new(),
        agent_id: subject.agent_id,
        step_id: subject.step.step_id,
        send_id: None,
        state: SubjectRequestState::Armed,
        input_plan_ref: subject.step.input_plan_ref.clone().unwrap(),
        payload_digest: Digest::blake3(&serde_json::to_vec(&input.payload).unwrap()),
        provider_binding_digest: Digest::blake3(
            &serde_json::to_vec(&input.provider_binding).unwrap(),
        ),
        terminal: None,
        resolved_terminal: None,
        created_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
    };
    let old = subject.step.record_revision;
    subject.step.state = SubjectStepState::AwaitingModel;
    subject.step.active_request_id = Some(attempt.request_id);
    subject.step.record_revision = RecordRevision(old.0 + 1);
    subject
        .store
        .upsert_step_arming_request(&subject.step, &subject.head, old, None, &attempt)
        .unwrap();
    attempt
}

fn receipt(
    subject: &SubjectLoopState,
    attempt: &SubjectRequestAttempt,
    status: InferenceStatus,
    kind: TerminationKind,
) {
    let input = super::super::frozen_input(&subject.store, &subject.step).unwrap();
    let binding = input.provider_binding.unwrap();
    let result = InferenceResult {
        request_id: attempt.request_id,
        status,
        response: None,
        effective: EffectiveInference {
            profile_id: binding.profile_id().into(),
            profile_revision: binding.profile_revision(),
            api_version: binding.api_version().map(str::to_owned),
            max_tokens: binding.effective_wire_max_tokens(input.payload.max_tokens),
            native_options: input.payload.native_options.clone(),
            provider_binding: binding.clone(),
        },
        termination: TerminationEvidence {
            kind,
            stop_reason: None,
            max_tokens: None,
            output_tokens: None,
            length: false,
        },
        purpose: RequestPurpose::Subject,
        stream: None,
        quota_headers: vec![],
    };
    let sink = crate::subject_receipt::SubjectReceiptSink {
        store: subject.store.clone(),
        agent_id: subject.agent_id,
        step_id: subject.step.step_id,
        request_id: attempt.request_id,
        input_plan_ref: attempt.input_plan_ref.clone(),
        payload_digest: attempt.payload_digest.clone(),
        provider_binding_digest: attempt.provider_binding_digest.clone(),
        binding,
        payload: input.payload,
    };
    sink.record(&result).unwrap();
}

/// Both proofs that the send boundary never passed reopen the same way: an
/// Armed-only row, and the `cancelled` + never_dispatched receipt a stopping
/// broker seals for a request still queued.
#[tokio::test]
async fn armed_unsent_reopen_records_positive_retry_without_capacity_debt() {
    for stopped_broker_receipt in [false, true] {
        let (dir, store, agent) = fixture();
        let (_old_broker, handle) = broker();
        let mut subject = state(store.clone(), agent).unwrap().with_broker(handle);
        let attempt = arm(&mut subject).await;
        if stopped_broker_receipt {
            receipt(
                &subject,
                &attempt,
                InferenceStatus::Cancelled,
                TerminationKind::NeverDispatched,
            );
        }
        let original_seal = subject.step.input_plan_ref.clone();
        drop(subject);
        drop(store);
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
        let (_new_broker, handle) = broker();
        let mut subject = state(store.clone(), agent)
            .unwrap()
            .with_broker(handle.clone());
        execute_step(1, &[], &mut subject, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            handle.active_count(),
            0,
            "a request that never sent cannot consume a broker slot"
        );
        assert_eq!(subject.step.state, SubjectStepState::RetryPending);
        assert_eq!(subject.step.input_plan_ref, original_seal);
        let proof: SubjectRetryEvidence = serde_json::from_slice(
            &store
                .cas
                .read_object(&subject.step.retry_reason_ref.as_ref().unwrap().digest)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(proof.request_id, attempt.request_id);
        assert!(matches!(proof.fact, InferenceRetryFact::NeverDispatched));
        let retained = store
            .subject_request_attempt(attempt.request_id)
            .unwrap()
            .unwrap()
            .state;
        assert_eq!(
            retained,
            if stopped_broker_receipt {
                SubjectRequestState::Terminal
            } else {
                SubjectRequestState::Armed
            }
        );
        assert_eq!(
            store
                .subject_request_attempts_for_step(agent, attempt.step_id)
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn terminal_refusals_reopen_with_live_policy_instead_of_model_text_adoption() {
    let cases = [
        (
            InferenceStatus::Rejected { http_status: 429 },
            TerminationKind::TransportRejected,
            SubjectStepState::RetryPending,
            "provider rejection persisted",
        ),
        (
            InferenceStatus::Rejected { http_status: 401 },
            TerminationKind::TransportRejected,
            SubjectStepState::RetryPending,
            "PROVIDER_REJECTED",
        ),
        (
            InferenceStatus::Rejected { http_status: 500 },
            TerminationKind::TransportRejected,
            SubjectStepState::RetryPending,
            "PROVIDER_REJECTED",
        ),
        (
            InferenceStatus::Failed,
            TerminationKind::ProviderTerminal,
            SubjectStepState::Planned,
            "without a usable result",
        ),
        (
            InferenceStatus::Unavailable,
            TerminationKind::NeverDispatched,
            SubjectStepState::RetryPending,
            "MODEL_PROVIDER_UNAVAILABLE",
        ),
        (
            InferenceStatus::InvalidRequest {
                code: WireErrorCode::MessageRuleViolation,
            },
            TerminationKind::NeverDispatched,
            SubjectStepState::Planned,
            "PROVIDER_MESSAGE_RULE_VIOLATION",
        ),
    ];
    for (status, kind, next, expected_error) in cases {
        let refused = match &status { InferenceStatus::Rejected { http_status } => Some(*http_status), _ => None };
        let (dir, store, agent) = fixture();
        let (_old_broker, handle) = broker();
        let mut subject = state(store.clone(), agent).unwrap().with_broker(handle);
        let attempt = arm(&mut subject).await;
        receipt(&subject, &attempt, status, kind);
        let terminal = store
            .subject_request_attempt(attempt.request_id)
            .unwrap()
            .unwrap()
            .terminal
            .unwrap();
        drop(subject);
        drop(store);
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
        let (_new_broker, handle) = broker();
        let mut subject = state(store.clone(), agent)
            .unwrap()
            .with_broker(handle.clone());
        let error = execute_step(1, &[], &mut subject, &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(expected_error),
            "wrong typed refusal: {error}"
        );
        assert_eq!(handle.active_count(), 0);
        assert!(subject.step.model_result_ref.is_none());
        assert_eq!(subject.head.committed_step_no, 0);
        assert_eq!(subject.step.state, next);
        // A selection with new input is a new step of the same position.
        assert_eq!(subject.step.step_id == attempt.step_id, next == SubjectStepState::RetryPending);
        if next == SubjectStepState::RetryPending {
            let proof: SubjectRetryEvidence = serde_json::from_slice(
                &store
                    .cas
                    .read_object(&subject.step.retry_reason_ref.as_ref().unwrap().digest)
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(proof.request_id, attempt.request_id);
            assert!(match proof.fact {
                InferenceRetryFact::ProviderRejected { http_status } => Some(http_status) == refused,
                InferenceRetryFact::NeverDispatched => refused.is_none(),
                _ => false,
            });
        }
        let retained = store
            .subject_request_attempt(attempt.request_id)
            .unwrap()
            .unwrap();
        assert_eq!(retained.state, SubjectRequestState::Terminal);
        assert_eq!(retained.terminal.unwrap().result_ref, terminal.result_ref);
    }
}

/// A plugin change between the seal and the send used to return the same
/// conflict on every resume, until the old graph was installed again.
#[tokio::test]
async fn a_changed_hook_graph_plans_the_unsent_step_again() {
    let (_dir, store, agent) = fixture();
    let (_broker, handle) = broker();
    let mut subject = state(store.clone(), agent).unwrap().with_broker(handle);
    let cancel = CancellationToken::new();
    cancel.cancel();
    execute_step(1, &[], &mut subject, &cancel).await.unwrap();
    assert_eq!(subject.step.state, SubjectStepState::Preparing);
    let sealed = subject.step.step_id;

    let registry = shenko_kernel::hooks::HookRegistry::new();
    registry.install_generation(vec![super::hook_entry(EntityId::new(), EntityId::new(), "later")]).unwrap();
    subject = subject.with_hooks(Arc::new(registry));
    execute_step(1, &[], &mut subject, &cancel).await.unwrap();
    assert_eq!(subject.step.state, SubjectStepState::Planned);
    assert_ne!(subject.step.step_id, sealed);
    execute_step(1, &[], &mut subject, &cancel).await.unwrap();
    assert_eq!(subject.step.state, SubjectStepState::Preparing, "the new step is sealed under the current graph");
    // An input the provider refused is planned again only when its refusal
    // was reconciled with a changed route.
    let attempt = arm(&mut subject).await;
    receipt(&subject, &attempt, InferenceStatus::Rejected { http_status: 400 }, TerminationKind::TransportRejected);
    let replan = |subject: &SubjectLoopState| subject.store.reselect_inference_input(
        &subject.head, &subject.step, shenko_store::subject_request::InferenceReselection::HookGraphChanged);
    super::super::record_retry(&mut subject, InferenceRetryFact::DispatchLost { reason: "refused".into() }).unwrap();
    assert!(replan(&subject).is_err());
    super::super::record_retry(&mut subject, InferenceRetryFact::OperatorReconciled { reason: "new route".into() }).unwrap();
    replan(&subject).unwrap();
}

#[tokio::test]
async fn unknown_dispatch_recovery_keeps_capacity_and_original_evidence() {
    for (terminal_unknown, live_delivery) in [(false, false), (true, false), (true, true)] {
        let (dir, store, agent) = fixture();
        let (_old_broker, handle) = broker();
        let mut subject = state(store.clone(), agent).unwrap().with_broker(handle);
        let attempt = arm(&mut subject).await;
        store
            .mark_subject_request_dispatched(attempt.request_id)
            .unwrap();
        if terminal_unknown {
            receipt(
                &subject,
                &attempt,
                InferenceStatus::Failed,
                TerminationKind::Unknown,
            );
        }
        if live_delivery {
            let result = crate::subject_receipt::read_terminal_result(
                &store,
                &store
                    .subject_request_attempt(attempt.request_id)
                    .unwrap()
                    .unwrap(),
            )
            .unwrap()
            .unwrap();
            let input = super::super::frozen_input(&store, &subject.step).unwrap();
            assert!(super::super::admit_model_result(&mut subject, &input, &result, None).is_err());
            assert_eq!(subject.step.state, SubjectStepState::RetryPending);
            let proof: SubjectRetryEvidence = serde_json::from_slice(
                &store
                    .cas
                    .read_object(&subject.step.retry_reason_ref.as_ref().unwrap().digest)
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(proof.request_id, attempt.request_id);
            assert!(matches!(
                proof.fact,
                InferenceRetryFact::DispatchLost { .. }
            ));
            assert!(subject.step.decision_ref.is_none());
            assert_eq!(
                store
                    .subject_request_attempts_for_step(agent, attempt.step_id)
                    .unwrap()
                    .len(),
                1
            );
            continue;
        }
        let prior = store
            .subject_request_attempt(attempt.request_id)
            .unwrap()
            .unwrap();
        drop(subject);
        drop(store);
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
        let (_new_broker, handle) = broker();
        let mut subject = state(store.clone(), agent)
            .unwrap()
            .with_broker(handle.clone());
        execute_step(1, &[], &mut subject, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            handle.active_count(),
            1,
            "unknown dispatch is not proof of release"
        );
        assert_eq!(subject.step.state, SubjectStepState::RetryPending);
        let proof: SubjectRetryEvidence = serde_json::from_slice(
            &store
                .cas
                .read_object(&subject.step.retry_reason_ref.as_ref().unwrap().digest)
                .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            proof.fact,
            InferenceRetryFact::DispatchLost { .. }
        ));
        assert_eq!(proof.request_id, attempt.request_id);
        let retained = store
            .subject_request_attempt(attempt.request_id)
            .unwrap()
            .unwrap();
        assert_eq!(retained.state, prior.state);
        assert_eq!(retained.attempt_id, prior.attempt_id);
        assert_eq!(
            retained
                .terminal
                .as_ref()
                .and_then(|t| t.result_ref.as_ref()),
            prior.terminal.as_ref().and_then(|t| t.result_ref.as_ref())
        );
        assert_eq!(
            store
                .subject_request_attempts_for_step(agent, attempt.step_id)
                .unwrap()
                .len(),
            1
        );
        // The step is planned anew; its old request stays a debt of a restart
        // until the engine was seen to have ended it. The outcome never changes.
        store.reselect_inference_input(&subject.head, &subject.step,
            shenko_store::subject_request::InferenceReselection::Interrupted("test")).unwrap();
        let charged = || {
            let (_broker, handle) = broker();
            super::super::restore_inference_accounting(&store, agent, &handle).unwrap();
            handle.active_count()
        };
        assert_eq!((store.retired_inference_debts(agent).unwrap().len(), charged()), (1, 1));
        store.record_ended_inferences(&[(attempt.request_id, vec!["idle".into()])]).unwrap();
        assert_eq!((store.retired_inference_debts(agent).unwrap().len(), charged()), (0, 0));
        let unknown = store.subject_request_attempt(attempt.request_id).unwrap().unwrap();
        assert_eq!(serde_json::to_value(unknown).unwrap(), serde_json::to_value(retained).unwrap());
    }
}

/// 单槽恢复先观测原引擎。忙碌时不派发，空闲后新请求完成同一步的唯一 S1。
#[tokio::test]
async fn the_live_loop_recovers_original_unknown_and_finishes_in_one_slot() {
    for terminal_unknown in [false, true] {
        let (dir, store, agent) = fixture();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let provider = LocalModelProvider::new(endpoint, "recovery-fixture".into());
        let (_old, old_handle) = Broker::with_local_provider(provider.clone(), 1).unwrap();
        let mut subject = state(store.clone(), agent).unwrap().with_broker(old_handle);
        let attempt = arm(&mut subject).await;
        store
            .mark_subject_request_dispatched(attempt.request_id)
            .unwrap();
        if terminal_unknown {
            receipt(
                &subject,
                &attempt,
                InferenceStatus::Failed,
                TerminationKind::Unknown,
            );
        }
        let prior = store
            .subject_request_attempt(attempt.request_id)
            .unwrap()
            .unwrap();
        drop((subject, store));
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
        let (signals, mut observations) = tokio::sync::mpsc::unbounded_channel();
        let idle = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_idle = idle.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut method = [0; 1];
                if socket.peek(&mut method).await.unwrap() == 0 {
                    continue;
                }
                let (mime, body) = if method == *b"G" {
                    let mut headers = Vec::new();
                    while !headers.ends_with(b"\r\n\r\n") {
                        headers.push(socket.read_u8().await.unwrap());
                    }
                    assert!(headers.starts_with(b"GET /metrics "));
                    let busy = u8::from(!server_idle.load(std::sync::atomic::Ordering::Acquire));
                    let labels = r#"{model_name="recovery-fixture",engine="0"}"#;
                    signals
                        .send(if busy > 0 { "busy" } else { "idle" })
                        .unwrap();
                    (
                        "text/plain",
                        format!(
                            "vllm:num_requests_running{labels} {busy}\nvllm:num_requests_waiting{labels} 0\n"
                        ),
                    )
                } else {
                    let wire = read_wire(&mut socket).await;
                    assert_eq!(wire["model"], "recovery-fixture");
                    signals.send("dispatch").unwrap();
                    ("application/json", observing_body())
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {mime}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let (broker, handle) = Broker::with_local_provider(provider, 1).unwrap();
        super::super::restore_inference_accounting(&store, agent, &handle).unwrap();
        let runner = tokio::spawn(broker.run());
        let subject = state(store.clone(), agent)
            .unwrap()
            .with_broker(handle.clone());
        let cancel = CancellationToken::new();
        let decision_loop = tokio::spawn(super::super::run_subject_loop(subject, cancel.clone()));
        tokio::time::timeout(Duration::from_secs(30), async {
            assert_eq!(observations.recv().await, Some("busy"));
            assert_eq!(handle.active_count(), 1);
            assert_eq!(store.load_subject(agent).unwrap().0.committed_step_no, 0);
            idle.store(true, std::sync::atomic::Ordering::Release);
            while let Some(observation) = observations.recv().await {
                if observation == "idle" {
                    break;
                }
                assert_eq!(observation, "busy");
            }
            assert_eq!(observations.recv().await, Some("dispatch"));
            while store.load_subject(agent).unwrap().0.committed_step_no == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the new attempt must obtain a terminal result in the single slot");
        cancel.cancel();
        decision_loop.await.unwrap().unwrap();
        handle.request_stop();
        runner.await.unwrap();
        server.abort();
        let (head, successor) = store.load_subject(agent).unwrap();
        assert_eq!(head.committed_step_no, 1);
        let committed = store
            .get_step(&head.branch_id, attempt.step_id)
            .unwrap()
            .unwrap();
        assert_eq!(committed.state, SubjectStepState::Committed);
        assert_eq!(successor.created_by_step_id, Some(committed.step_id));
        let attempts = store
            .subject_request_attempts_for_step(agent, attempt.step_id)
            .unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].request_id, prior.request_id);
        assert_eq!(attempts[0].attempt_id, prior.attempt_id);
        assert_eq!(attempts[0].state, prior.state);
        assert_eq!(
            attempts[0]
                .terminal
                .as_ref()
                .and_then(|t| t.result_ref.as_ref()),
            prior.terminal.as_ref().and_then(|t| t.result_ref.as_ref())
        );
        assert_ne!(attempts[1].request_id, prior.request_id);
        assert_ne!(attempts[1].attempt_id, prior.attempt_id);
        assert_eq!(committed.active_request_id, Some(attempts[1].request_id));
        assert_eq!(
            attempts[1].terminal.as_ref().unwrap().outcome["status"],
            "success"
        );
        let evidence: SubjectRetryEvidence = serde_json::from_slice(
            &super::super::read_sealed(&store, committed.retry_reason_ref.as_ref().unwrap())
                .unwrap(),
        )
        .unwrap();
        let InferenceRetryFact::RuntimeReconciled {
            attempt_id,
            dispatch_lost_ref,
        } = evidence.fact
        else {
            panic!("missing runtime reconciliation")
        };
        assert_eq!(attempt_id, prior.attempt_id);
        let original: SubjectRetryEvidence =
            serde_json::from_slice(&super::super::read_sealed(&store, &dispatch_lost_ref).unwrap())
                .unwrap();
        assert_eq!(original.request_id, prior.request_id);
        assert!(matches!(
            original.fact,
            InferenceRetryFact::DispatchLost { .. }
        ));
    }
}

/// 显式暂停阻止下一次准入；历史人工对账记录仍可恢复。
#[tokio::test]
async fn operator_reconciliation_unblocks_dispatch_lost_and_keeps_original_unknown_immutable() {
    let (dir, store, agent) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(serve(
        listener,
        "reconcile-fixture",
        vec![("200 OK", observing_body())],
        wires_tx,
    ));

    let (_old_broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "reconcile-fixture".into()),
        1,
    )
    .unwrap();
    let mut subject = state(store.clone(), agent).unwrap().with_broker(handle);
    let attempt = arm(&mut subject).await;
    store
        .mark_subject_request_dispatched(attempt.request_id)
        .unwrap();
    receipt(
        &subject,
        &attempt,
        InferenceStatus::Failed,
        TerminationKind::Unknown,
    );
    let prior = store
        .subject_request_attempt(attempt.request_id)
        .unwrap()
        .unwrap();
    drop(subject);
    drop(store);

    // First reopen converts AwaitingModel -> RetryPending(DispatchLost).
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let (_b1, h1) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "reconcile-fixture".into()),
        1,
    )
    .unwrap();
    let mut subject = state(store.clone(), agent).unwrap().with_broker(h1);
    execute_step(1, &[], &mut subject, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(subject.step.state, SubjectStepState::RetryPending);
    drop(subject);

    // A pending pause during reconstruction cannot authorize a second send for the lost request.
    let pause = EntityId::new();
    store.request_subject_quiesce(agent, pause).unwrap();
    let (_b2, h2) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "reconcile-fixture".into()),
        1,
    )
    .unwrap();
    let mut subject = state(store.clone(), agent).unwrap().with_broker(h2);
    let decision = super::super::retry_continuation(&mut subject, None, false, &CancellationToken::new()).unwrap();
    assert!(matches!(decision, super::super::RetryDecision::Stopped(_)));
    assert_eq!(
        store
            .subject_request_attempts_for_step(agent, attempt.step_id)
            .unwrap()
            .len(),
        1
    );

    let (head, step) = store.load_subject(agent).unwrap();
    let mut next = step.clone();
    next.state = SubjectStepState::AwaitingModel;
    next.record_revision = step.record_revision.next();
    next.active_request_id = Some(EntityId::new());
    assert!(
        store
            .upsert_step(&next, &head, step.record_revision)
            .is_err()
    );
    assert!(wires_rx.try_recv().is_err());
    store.resume_subject_quiesce(agent, pause).unwrap();

    // Explicit operator reconciliation transitions DispatchLost -> OperatorReconciled.
    let reconciled = store
        .reconcile_subject_dispatch_debt(agent, "operator confirmed local vLLM terminated")
        .unwrap();
    assert_eq!(reconciled.state, SubjectStepState::RetryPending);
    assert_eq!(reconciled.active_request_id, Some(attempt.request_id));
    let proof: SubjectRetryEvidence = serde_json::from_slice(
        &store
            .cas
            .read_object(&reconciled.retry_reason_ref.as_ref().unwrap().digest)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(proof.request_id, attempt.request_id);
    assert!(matches!(
        proof.fact,
        InferenceRetryFact::OperatorReconciled { .. }
    ));

    // Next loop pass resumes cleanly under a brand-new request id and commits step 1.
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint, "reconcile-fixture".into()),
        2,
    )
    .unwrap();
    let broker_task = tokio::spawn(broker.run());
    let subject = state(store.clone(), agent).unwrap().with_broker(handle);
    let cancel = CancellationToken::new();
    let loop_task = tokio::spawn(super::super::run_subject_loop(subject, cancel.clone()));
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let (head, _) = store.load_subject(agent).unwrap();
            if head.committed_step_no >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("reconciled step must resume and commit");
    cancel.cancel();
    let stopped = tokio::time::timeout(Duration::from_secs(10), loop_task)
        .await
        .expect("loop settles cleanly after cancel");
    assert!(
        matches!(&stopped, Ok(Ok(()))),
        "unexpected stop: {stopped:?}"
    );
    server.abort();
    broker_task.abort();

    assert!(
        wires_rx.try_recv().is_ok(),
        "reconciled retry reached provider"
    );
    let attempts = store
        .subject_request_attempts_for_step(agent, attempt.step_id)
        .unwrap();
    assert_eq!(
        attempts.len(),
        2,
        "must preserve original attempt and arm one fresh attempt"
    );
    assert_eq!(attempts[0].request_id, attempt.request_id);
    assert_ne!(attempts[1].request_id, attempt.request_id);
    let retained = store
        .subject_request_attempt(attempt.request_id)
        .unwrap()
        .unwrap();
    assert_eq!(retained.state, prior.state);
    assert_eq!(retained.attempt_id, prior.attempt_id);
    assert_eq!(
        retained
            .terminal
            .as_ref()
            .and_then(|t| t.result_ref.as_ref()),
        prior.terminal.as_ref().and_then(|t| t.result_ref.as_ref()),
    );
}

#[tokio::test]
async fn runtime_reconciled_retry_rebinds_s0_across_local_timeout_and_max_tokens_upgrade() {
    let (dir, store, agent) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(serve(
        listener,
        "reconcile-upgrade",
        vec![("200 OK", observing_body())],
        wires_tx,
    ));

    // Original Local binding with the default observation window
    // with bounded max_tokens = Some(8192) and live-probed capabilities (as on doesagent).
    let old_provider = LocalModelProvider::new(endpoint.clone(), "reconcile-upgrade".into());
    let old_binding = old_provider.binding();
    let (_old_broker, old_handle) = Broker::with_local_provider(old_provider, 1).unwrap();
    let mut subject = state(store.clone(), agent).unwrap().with_broker(old_handle);
    subject.max_tokens = Some(8192);
    subject.model_capabilities = Some(Arc::new(ProviderCapabilities {
        binding: old_binding.clone(),
        max_context_tokens: Some(409_600),
        vision: None,
    }));
    let attempt = arm(&mut subject).await;
    let old_plan_ref = attempt.input_plan_ref.clone();
    let old_plan_bytes = store.cas.read_object(&old_plan_ref.digest).unwrap();
    let old_context_revision = subject.step.context_revision;
    let old_input = super::super::frozen_input(&store, &subject.step).unwrap();
    assert_eq!(old_input.payload.max_tokens, Some(8192));
    assert_eq!(
        old_input.context.capabilities.as_ref().map(|c| &c.binding),
        Some(&old_binding)
    );
    store
        .mark_subject_request_dispatched(attempt.request_id)
        .unwrap();
    receipt(
        &subject,
        &attempt,
        InferenceStatus::Failed,
        TerminationKind::Unknown,
    );
    drop(subject);
    drop(store);

    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    // Upgraded Local binding (request_timeout_ms: Some(600000), serializer_revision: 5)
    // and unbounded subject max_tokens = None.
    let upgraded_provider = LocalModelProvider::new(endpoint, "reconcile-upgrade".into())
        .with_request_timeout_ms(600_000)
        .unwrap();
    let upgraded_binding = upgraded_provider.binding();
    assert_ne!(Some(&upgraded_binding), old_input.provider_binding.as_ref());
    let (broker, handle) = Broker::with_local_provider(upgraded_provider, 2).unwrap();
    let broker_task = tokio::spawn(broker.run());
    let mut subject = state(store.clone(), agent).unwrap().with_broker(handle);
    subject.max_tokens = None;
    let cancel = CancellationToken::new();
    let loop_task = tokio::spawn(super::super::run_subject_loop(subject, cancel.clone()));

    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let (head, _) = store.load_subject(agent).unwrap();
            if head.committed_step_no >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("runtime-reconciled step must re-bind S0 and commit");
    cancel.cancel();
    let stopped = tokio::time::timeout(Duration::from_secs(10), loop_task)
        .await
        .expect("loop settles cleanly after cancel");
    assert!(
        matches!(&stopped, Ok(Ok(()))),
        "unexpected stop: {stopped:?}"
    );
    server.abort();
    broker_task.abort();

    let wire = wires_rx
        .try_recv()
        .expect("rebound retry must reach upgraded provider");
    assert!(
        wire.get("max_tokens").is_none(),
        "upgraded unbounded max_tokens must take effect on wire: {wire}"
    );
    let attempts = store
        .subject_request_attempts_for_step(agent, attempt.step_id)
        .unwrap();
    assert_eq!(
        attempts.len(),
        2,
        "must preserve original attempt and arm rebound attempt"
    );
    assert_eq!(attempts[0].request_id, attempt.request_id);
    assert_eq!(
        attempts[0].input_plan_ref, old_plan_ref,
        "original attempt input_plan_ref stays immutable"
    );
    assert_eq!(
        store.cas.read_object(&old_plan_ref.digest).unwrap(),
        old_plan_bytes
    );

    let rebound_attempt = &attempts[1];
    assert_ne!(rebound_attempt.request_id, attempt.request_id);
    assert_ne!(rebound_attempt.input_plan_ref, old_plan_ref);
    let (head, _) = store.load_subject(agent).unwrap();
    let committed = store
        .get_step(&head.branch_id, attempt.step_id)
        .unwrap()
        .unwrap();
    assert_eq!(committed.state, SubjectStepState::Committed);
    assert_eq!(
        committed.input_plan_ref.as_ref(),
        Some(&rebound_attempt.input_plan_ref)
    );
    assert_eq!(committed.context_revision, old_context_revision);
    let rebound_input = super::super::frozen_input(&store, &committed).unwrap();
    assert_eq!(
        rebound_input.provider_binding.as_ref(),
        Some(&upgraded_binding)
    );
    assert_eq!(
        rebound_input.provider_selection.binding.as_ref(),
        Some(&upgraded_binding)
    );
    assert_eq!(
        rebound_input
            .context
            .capabilities
            .as_ref()
            .map(|c| (&c.binding, c.max_context_tokens)),
        Some((&upgraded_binding, Some(409_600))),
        "same physical endpoint+model upgrade must refresh capabilities.binding so frozen_input succeeds on reopen"
    );
    assert_eq!(rebound_input.payload.max_tokens, None);

    // Rebinding onto a different model must drop stale capabilities rather than misattributing them.
    let mut diff_model_input = rebound_input;
    let other_binding =
        LocalModelProvider::new("http://127.0.0.1:1".into(), "other-model".into()).binding();
    super::super::rebind_reconciled_input(&mut diff_model_input, &other_binding, None, None, None).unwrap();
    assert_eq!(
        diff_model_input.provider_binding.as_ref(),
        Some(&other_binding)
    );
    assert_eq!(
        diff_model_input.provider_selection.binding.as_ref(),
        Some(&other_binding)
    );
    assert!(diff_model_input.context.capabilities.is_none());
}

#[tokio::test]
async fn non_reconciled_binding_mismatch_fails_closed_and_store_refuses_mutated_input_plan() {
    use shenko_types::error::ShenkoError;

    // Part A: Preparing step with mismatched upgraded binding fails closed.
    let (_dir_a, store_a, agent_a) = fixture();
    let (_old_b_a, old_h_a) = Broker::with_local_provider(
        LocalModelProvider::new("http://127.0.0.1:1".into(), "mismatch-prep".into()),
        1,
    )
    .unwrap();
    let mut subject_a = state(store_a.clone(), agent_a)
        .unwrap()
        .with_broker(old_h_a);
    let cancel_a = CancellationToken::new();
    cancel_a.cancel();
    execute_step(1, &[], &mut subject_a, &cancel_a)
        .await
        .unwrap();
    assert_eq!(subject_a.step.state, SubjectStepState::Preparing);
    let prep_plan_ref = subject_a.step.input_plan_ref.clone().unwrap();

    let upgraded_a = LocalModelProvider::new("http://127.0.0.1:1".into(), "mismatch-prep".into())
        .with_request_timeout_ms(600_000)
        .unwrap();
    let (_upg_b_a, upg_h_a) = Broker::with_local_provider(upgraded_a, 1).unwrap();
    let mut subject_a = state(store_a.clone(), agent_a)
        .unwrap()
        .with_broker(upg_h_a);
    let err_a = execute_step(1, &[], &mut subject_a, &CancellationToken::new())
        .await
        .unwrap_err();
    match err_a {
        ShenkoError::Protocol(p) => assert_eq!(p.code, "MODEL_PROVIDER_BINDING_MISMATCH"),
        other => panic!("expected MODEL_PROVIDER_BINDING_MISMATCH for Preparing, got {other:?}"),
    }
    assert_eq!(subject_a.step.state, SubjectStepState::Preparing);
    assert_eq!(subject_a.step.input_plan_ref.as_ref(), Some(&prep_plan_ref));
    assert!(
        store_a
            .subject_request_attempts_for_step(agent_a, subject_a.step.step_id)
            .unwrap()
            .is_empty()
    );

    // Part B: RetryPending(NeverDispatched) fails closed on mismatch AND store
    // refuses mutated input_plan_ref without OperatorReconciled evidence.
    let (dir_b, store_b, agent_b) = fixture();
    let (_old_b_b, old_h_b) = Broker::with_local_provider(
        LocalModelProvider::new("http://127.0.0.1:1".into(), "mismatch-retry".into()),
        1,
    )
    .unwrap();
    let mut subject_b = state(store_b.clone(), agent_b)
        .unwrap()
        .with_broker(old_h_b);
    let attempt_b = arm(&mut subject_b).await;
    let orig_plan_ref = attempt_b.input_plan_ref.clone();
    drop(subject_b);
    drop(store_b);

    let store_b = Arc::new(Store::open(dir_b.join("store.db"), dir_b.join("cas")).unwrap());
    let (_reopen_b, reopen_h) = Broker::with_local_provider(
        LocalModelProvider::new("http://127.0.0.1:1".into(), "mismatch-retry".into()),
        1,
    )
    .unwrap();
    let mut subject_b = state(store_b.clone(), agent_b)
        .unwrap()
        .with_broker(reopen_h);
    execute_step(1, &[], &mut subject_b, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(subject_b.step.state, SubjectStepState::RetryPending);
    assert_eq!(subject_b.step.input_plan_ref.as_ref(), Some(&orig_plan_ref));

    let upgraded_b = LocalModelProvider::new("http://127.0.0.1:1".into(), "mismatch-retry".into())
        .with_request_timeout_ms(600_000)
        .unwrap();
    let upgraded_binding_b = upgraded_b.binding();
    let (_upg_b_b, upg_h_b) = Broker::with_local_provider(upgraded_b, 1).unwrap();
    let mut subject_b = state(store_b.clone(), agent_b)
        .unwrap()
        .with_broker(upg_h_b);
    let err_b = execute_step(1, &[], &mut subject_b, &CancellationToken::new())
        .await
        .unwrap_err();
    match err_b {
        ShenkoError::Protocol(p) => assert_eq!(p.code, "MODEL_PROVIDER_BINDING_MISMATCH"),
        other => {
            panic!("expected MODEL_PROVIDER_BINDING_MISMATCH for NeverDispatched, got {other:?}")
        }
    }
    assert_eq!(subject_b.step.input_plan_ref.as_ref(), Some(&orig_plan_ref));
    assert_eq!(
        store_b
            .subject_request_attempts_for_step(agent_b, attempt_b.step_id)
            .unwrap()
            .len(),
        1
    );

    // Store layer must also refuse direct input_plan_ref mutation on RetryPending(NeverDispatched).
    let (head_b, mut mutated_step) = store_b.load_subject(agent_b).unwrap();
    let mut mutated_input = super::super::frozen_input(&store_b, &mutated_step).unwrap();
    mutated_input.provider_binding = Some(upgraded_binding_b);
    let mutated_ref = store_b
        .cas
        .seal_object(
            &serde_json::to_vec(&mutated_input).unwrap(),
            "application/json",
            "input_plans",
            "subject_step_input",
            mutated_input.schema_version,
        )
        .unwrap()
        .object;
    assert_ne!(mutated_ref, orig_plan_ref);
    let expected_rev = mutated_step.record_revision;
    let new_req_id = EntityId::new();
    mutated_step.state = SubjectStepState::AwaitingModel;
    mutated_step.active_request_id = Some(new_req_id);
    mutated_step.input_plan_ref = Some(mutated_ref.clone());
    mutated_step.record_revision = RecordRevision(expected_rev.0 + 1);
    let mutated_attempt = SubjectRequestAttempt {
        schema_version: 1,
        request_id: new_req_id,
        attempt_id: EntityId::new(),
        agent_id: agent_b,
        step_id: mutated_step.step_id,
        send_id: None,
        state: SubjectRequestState::Armed,
        input_plan_ref: mutated_ref,
        payload_digest: Digest::blake3(&serde_json::to_vec(&mutated_input.payload).unwrap()),
        provider_binding_digest: Digest::blake3(
            &serde_json::to_vec(&mutated_input.provider_binding).unwrap(),
        ),
        terminal: None,
        resolved_terminal: None,
        created_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
    };
    let store_err = store_b
        .upsert_step_arming_request(&mutated_step, &head_b, expected_rev, None, &mutated_attempt)
        .unwrap_err();
    assert!(
        matches!(store_err, ShenkoError::Conflict(_)),
        "store must refuse mutated input_plan_ref without OperatorReconciled, got {store_err:?}"
    );
}

#[tokio::test]
async fn s1_commit_skips_already_terminally_disposed_lineage_events_in_frozen_s0() {
    use shenko_types::{
        error::ShenkoError,
        inbox::{InboxEvent, InboxEventKind},
    };

    let (_dir, store, agent) = fixture();
    let ev_terminal = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        payload: serde_json::json!({"v": 1, "text": "ancestor terminal event"}),
        source: "web_ui".into(),
        created_at: chrono::Utc::now(),
    };
    let ev_deferred = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        payload: serde_json::json!({"v": 1, "text": "ancestor deferred event"}),
        source: "web_ui".into(),
        created_at: chrono::Utc::now(),
    };
    let ev_fresh = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        payload: serde_json::json!({"v": 1, "text": "fresh child branch event"}),
        source: "web_ui".into(),
        created_at: chrono::Utc::now(),
    };
    store.retain_inbox_event(agent, &ev_terminal).unwrap();
    store.retain_inbox_event(agent, &ev_deferred).unwrap();
    store.retain_inbox_event(agent, &ev_fresh).unwrap();

    // Parent branch step 1: terminally dispose ev_terminal and defer ev_deferred.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let dispose = |id, disposition, reason| {
        (
            "dispose",
            serde_json::json!({
                "event_id":id, "disposition":disposition, "reason":reason,
            }),
        )
    };
    let parent_body = chat_body(
        "Ancestor step done.",
        &[
            dispose(ev_terminal.event_id, "acknowledged", "handled on ancestor"),
            dispose(ev_deferred.event_id, "deferred", "revisit later"),
        ],
    );
    let (wires_tx, _wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(serve(listener, "s1-skip-disposed", vec![("200 OK", parent_body)], wires_tx));
    let (broker_runner, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint, "s1-skip-disposed".into()),
        1,
    )
    .unwrap();
    let broker_task = tokio::spawn(broker_runner.run());
    let mut parent_subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    execute_step(
        1,
        &[ev_terminal.clone(), ev_deferred.clone()],
        &mut parent_subject,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    server.abort();
    broker_task.abort();

    let ancestor_commit = store
        .event_disposition_commit(agent, ev_terminal.event_id)
        .unwrap()
        .expect("ev_terminal must be terminally disposed on ancestor branch");
    assert!(
        store
            .event_disposition_commit(agent, ev_deferred.event_id)
            .unwrap()
            .is_none(),
        "deferred event must remain undisposed for lineage terminal lookup"
    );

    // Fork a child branch, simulating a pre-PR-#449 frozen S0 that carried
    // ev_terminal + ev_deferred + ev_fresh and already reached ResultRecorded.
    let (parent_head, _) = store.load_subject(agent).unwrap();
    store
        .fork_subject_branch(&parent_head, BranchId(EntityId::new().0), "pre-449 lineage")
        .unwrap();
    let mut child_subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let child_step_no = child_subject.step.step_no;
    let cancel = CancellationToken::new();
    cancel.cancel();
    execute_step(
        child_step_no,
        &[ev_terminal.clone(), ev_deferred.clone(), ev_fresh.clone()],
        &mut child_subject,
        &cancel,
    )
    .await
    .unwrap();
    assert_eq!(child_subject.step.state, SubjectStepState::Preparing);

    let child_text = "Child branch reply.";
    let child_body = chat_body(
        child_text,
        &[
            dispose(ev_terminal.event_id, "acknowledged", "stale duplicate"),
            dispose(ev_deferred.event_id, "acknowledged", "now resolved"),
            dispose(ev_fresh.event_id, "acknowledged", "fresh handled"),
        ],
    );
    super::record_result_with_response(&store, &mut child_subject, child_text, &child_body);

    // Resuming from ResultRecorded must commit S1 cleanly without re-running inference,
    // skipping ev_terminal while disposing ev_deferred and ev_fresh.
    let mut resumed_child = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    assert_eq!(resumed_child.step.state, SubjectStepState::ResultRecorded);
    let committed_step_id = resumed_child.step.step_id;
    let result = execute_step(
        child_step_no,
        &[],
        &mut resumed_child,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(
        result.is_some(),
        "ResultRecorded step must commit S1 cleanly"
    );

    let (head_after, next_step) = store.load_subject(agent).unwrap();
    let committed = store
        .get_step(&head_after.branch_id, committed_step_id)
        .unwrap()
        .unwrap();
    assert_eq!(committed.state, SubjectStepState::Committed);
    let decision: StepDecision = serde_json::from_slice(
        &store
            .cas
            .read_object(&committed.decision_ref.as_ref().unwrap().digest)
            .unwrap(),
    )
    .unwrap();
    let disposed_ids: Vec<EntityId> = decision
        .event_dispositions
        .iter()
        .map(|d| d.event_id)
        .collect();
    assert_eq!(disposed_ids, vec![ev_deferred.event_id, ev_fresh.event_id]);
    assert_eq!(
        store
            .event_disposition_commit(agent, ev_deferred.event_id)
            .unwrap(),
        committed.commit_ref
    );
    assert_eq!(
        store
            .event_disposition_commit(agent, ev_fresh.event_id)
            .unwrap(),
        committed.commit_ref
    );
    assert_eq!(
        store
            .event_disposition_commit(agent, ev_terminal.event_id)
            .unwrap(),
        Some(ancestor_commit),
        "ancestor terminal disposition must remain immutable"
    );

    // Direct store commit with a duplicate ancestor-disposed event must remain strictly rejected.
    let mut strict_subject = state(store.clone(), agent).unwrap().with_broker(handle);
    let strict_cancel = CancellationToken::new();
    strict_cancel.cancel();
    execute_step(
        next_step.step_no,
        std::slice::from_ref(&ev_terminal),
        &mut strict_subject,
        &strict_cancel,
    )
    .await
    .unwrap();
    let strict_input = super::super::frozen_input(&store, &strict_subject.step).unwrap();
    let strict_body = chat_body(
        "dup",
        &[dispose(ev_terminal.event_id, "acknowledged", "duplicate")],
    );
    super::record_result_with_response(&store, &mut strict_subject, "dup", &strict_body);
    let mut strict_step = strict_subject.step.clone();
    let outcome = store.recorded_model_outcome(&strict_step).unwrap();
    let mut strict_output = crate::native_output::parse(
        strict_step.step_id,
        outcome.result_ref.clone(),
        "dup",
        &outcome,
        strict_input.offered_tools.as_deref().unwrap(),
        &crate::native_output::DecisionContext {
            child_only: &[],
            channels: &strict_subject.channels,
            events: &strict_input.events,
            wait: None,
            store: &store,
            source: &strict_input.context.source,
        },
        false,
    )
    .unwrap();
    strict_output
        .direct_input_ids
        .clone_from(&strict_input.direct_input_ids);
    let successor = EntityId::new();
    let dup_decision = StepDecision {
        schema_version: shenko_store::channel::DECISION_SCHEMA_VERSION,
        step_id: strict_step.step_id,
        output: strict_output,
        identity_intent: None,
        input_plan_ref: strict_step.input_plan_ref.clone().unwrap(),
        model_result_ref: strict_step.model_result_ref.clone(),
        applied_steering_refs: vec![],
        event_dispositions: vec![EventDisposition {
            event_id: ev_terminal.event_id,
            disposition: Disposition::Acknowledged,
            reason: Some("duplicate".into()),
            priority: None,
            review_after: None,
        }],
        delegated_task_intents: vec![],
        child_dialogue_intents: vec![],
        memory_intents: vec![],
        publication_intents: vec![],
        pending_obligations: vec![],
        attention_policy: None,
        policy_intents: vec![],
        evidence_refs: vec![],
        unknown_acknowledgements: vec![],
        successor_step_id: successor,
    };
    strict_step.state = SubjectStepState::Committed;
    strict_step.record_revision = RecordRevision(strict_step.record_revision.0 + 1);
    strict_step.decision_ref = Some(
        store
            .cas
            .seal_object(
                &serde_json::to_vec(&dup_decision).unwrap(),
                "application/json",
                "decisions",
                "StepDecision",
                dup_decision.schema_version,
            )
            .unwrap()
            .object,
    );
    let dup_err = store
        .commit_step_and_advance_head(&strict_step, &strict_subject.head, successor)
        .unwrap_err();
    assert!(
        matches!(&dup_err, ShenkoError::Conflict(msg) if msg.contains("event already disposed by a committed step")),
        "store.commit_step_and_advance_head must stay strict on duplicate ancestor disposition, got {dup_err:?}"
    );
}

#[tokio::test]
async fn shutdown_during_unsent_recovery_settles_without_resubmission() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let (_broker, handle) = broker();
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let attempt = arm(&mut subject).await;
    receipt(&subject, &attempt, InferenceStatus::Cancelled, TerminationKind::NeverDispatched);

    // 用真实准入检查固定交错顺序：循环已通过取消检查，恢复原请求时宿主开始停机。
    let cancel = CancellationToken::new();
    super::super::run_subject_loop_retaining_inbox(subject, cancel.clone(), || {
        cancel.cancel();
        handle.request_stop();
        true
    }).await?;
    let (head, step) = store.load_subject(agent)?;
    assert_eq!(head.next_step_id, attempt.step_id);
    assert_eq!(step.state, SubjectStepState::RetryPending);
    assert_eq!(step.active_request_id, Some(attempt.request_id));
    assert_eq!(store.subject_request_attempts_for_step(agent, attempt.step_id)?.len(), 1);

    // 同一个已关闭的 broker 在主体没有收到停机请求时仍须报错。
    let reopened = state(store.clone(), agent)?.with_broker(handle);
    let result = super::super::run_subject_loop(reopened, CancellationToken::new()).await;
    assert!(matches!(result, Err(shenko_types::error::ShenkoError::Conflict(message))
        if message.contains("broker queue is closed")));
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test]
async fn broker_admission_rejection_stops_with_durable_primary_cause() {
    use shenko_types::error::{ErrorScope, RetryStrategy, ShenkoError};

    let (dir, store, agent) = fixture();
    let (broker, handle) = broker();
    let subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let step_id = subject.step.step_id;
    let session_id = EntityId(subject.head.branch_id.0);
    // Closing the actual broker queue makes admission fail without a provider
    // call. The original Armed row and the positive retry evidence survive reopen.
    drop(broker);
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        super::super::run_subject_loop(subject, CancellationToken::new()),
    )
    .await
    .expect("a rejected admission stops instead of replaying")
    .unwrap_err();
    let ShenkoError::Protocol(protocol) = &error else {
        panic!("admission must retain its typed request error: {error}");
    };
    assert_eq!(protocol.code, "BROKER_ADMISSION_REJECTED");
    assert_eq!(protocol.scope, ErrorScope::Request);
    assert_eq!(protocol.retry, RetryStrategy::AfterReconcile);
    let primary = protocol.details["admission_error"].as_str().unwrap();
    assert!(
        primary.contains("BROKER_ADMISSION_CLOSED"),
        "wrong admission cause: {primary}"
    );
    let request_id: EntityId =
        serde_json::from_value(protocol.details["request_id"].clone()).unwrap();
    assert_eq!(protocol.details["outcome"], "never_dispatched");
    assert_eq!(protocol.details["unknown_charge_restored"], false);
    assert!(protocol.details["recovery_error"].is_null());
    assert!(protocol.details["retry_record_error"].is_null());
    assert_eq!(handle.active_count(), 0);
    assert_eq!(store.error_journal_dropped(), 0);
    drop(handle);
    drop(store);

    let reopened = Store::open(dir.join("store.db"), dir.join("cas")).unwrap();
    let (head, step) = reopened.load_subject(agent).unwrap();
    assert_eq!(head.committed_step_no, 0);
    assert_eq!(head.next_step_id, step_id);
    assert_eq!(step.state, SubjectStepState::RetryPending);
    assert_eq!(step.active_request_id, Some(request_id));
    let proof: SubjectRetryEvidence = serde_json::from_slice(
        &super::super::read_sealed(&reopened, step.retry_reason_ref.as_ref().unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(proof.request_id, request_id);
    assert!(matches!(proof.fact, InferenceRetryFact::NeverDispatched));
    let attempts = reopened
        .subject_request_attempts_for_step(agent, step_id)
        .unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].request_id, request_id);
    assert_eq!(attempts[0].state, SubjectRequestState::Armed);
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
    assert_eq!(
        events.len(),
        1,
        "a rejected admission journals one loop stop"
    );
    let data: serde_json::Value = serde_json::from_str(&events[0].data).unwrap();
    assert_eq!(data["kind"], "subject_loop");
    assert!(data["message"].as_str().unwrap().contains(primary));
    assert_eq!(data["extra"]["error"]["code"], protocol.code);
    assert_eq!(data["extra"]["error"]["scope"], "request");
    assert_eq!(data["extra"]["error"]["retry"], "after_reconcile");
    assert_eq!(data["extra"]["error"]["details"], protocol.details);
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn broker_admission_retry_state_read_failure_preserves_primary_and_journal() {
    use shenko_types::error::{ErrorScope, RetryStrategy, ShenkoError};

    let (dir, store, agent) = fixture();
    let (broker, handle) = broker();
    let subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let step_id = subject.step.step_id;
    let session_id = EntityId(subject.head.branch_id.0);
    // Corrupt only the armed step's JSON projection in its real arming
    // update. Both retry recording and the following load must then
    // fail to decode it, while the head and error journal remain writable.
    let connection = rusqlite::Connection::open(dir.join("store.db")).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER corrupt_armed_step_projection AFTER UPDATE ON subject_steps
         WHEN OLD.state='preparing' AND NEW.state='awaiting_model'
         BEGIN
             UPDATE subject_steps
             SET data=json_set(NEW.data, '$.record_revision', 'unreadable retry-state fixture')
             WHERE step_id=NEW.step_id;
         END;",
        )
        .unwrap();
    drop(connection);
    drop(broker);

    // Exercise execute_step, the compound retry_continuation error branch,
    // and the production journal projection through the actual subject loop.
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        super::super::run_subject_loop(subject, CancellationToken::new()),
    )
    .await
    .expect("an unreadable retry state must stop instead of replaying")
    .unwrap_err();
    let ShenkoError::Protocol(protocol) = &error else {
        panic!("the failed retry-state load replaced the primary error: {error}");
    };
    assert_eq!(protocol.code, "BROKER_ADMISSION_REJECTED");
    assert_eq!(protocol.scope, ErrorScope::Request);
    assert_eq!(protocol.retry, RetryStrategy::AfterReconcile);
    let primary = protocol.details["admission_error"].as_str().unwrap();
    assert!(
        primary.contains("BROKER_ADMISSION_CLOSED"),
        "wrong admission cause: {primary}"
    );
    let request_id: EntityId =
        serde_json::from_value(protocol.details["request_id"].clone()).unwrap();
    assert_eq!(protocol.details["outcome"], "never_dispatched");
    assert_eq!(protocol.details["unknown_charge_restored"], false);
    assert!(protocol.details["recovery_error"].is_null());
    assert!(
        protocol.details["retry_record_error"]
            .as_str()
            .unwrap()
            .contains("unreadable retry-state fixture")
    );
    assert_eq!(handle.active_count(), 0);
    assert!(
        store.ledger.writer_is_open(),
        "a projection decode failure leaves journaling available"
    );
    assert_eq!(store.error_journal_dropped(), 0);
    drop(handle);
    drop(store);

    let reopened = Store::open(dir.join("store.db"), dir.join("cas")).unwrap();
    assert!(
        matches!(reopened.load_subject(agent), Err(ShenkoError::Serde(_))),
        "the malformed durable projection was not silently repaired"
    );
    let attempts = reopened
        .subject_request_attempts_for_step(agent, step_id)
        .unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].request_id, request_id);
    assert_eq!(attempts[0].state, SubjectRequestState::Armed);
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
    assert_eq!(
        events.len(),
        1,
        "the compound failure journals one loop stop"
    );
    let data: serde_json::Value = serde_json::from_str(&events[0].data).unwrap();
    assert_eq!(data["kind"], "subject_loop");
    assert_eq!(data["journal_dropped_total"], 0);
    assert_eq!(data["extra"]["error"]["code"], "BROKER_ADMISSION_REJECTED");
    assert_eq!(data["extra"]["error"]["scope"], "request");
    assert_eq!(data["extra"]["error"]["retry"], "after_reconcile");
    assert_eq!(data["extra"]["error"]["details"], protocol.details);
    let secondary = data["extra"]["retry_state_error"]["message"]
        .as_str()
        .unwrap();
    assert!(
        secondary.starts_with("serde error:"),
        "wrong retry-state failure: {secondary}"
    );
    assert!(secondary.contains("unreadable retry-state fixture"));
    assert_eq!(
        data["message"],
        format!(
            "subject loop stopped on error: {error}: {primary}; durable retry state unreadable: {secondary}"
        )
    );
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Read one JSON request body from a loopback provider connection.
pub(super) async fn read_wire(socket: &mut TcpStream) -> serde_json::Value {
    let mut bytes = Vec::new();
    loop {
        let mut chunk = [0_u8; 4096];
        let count = socket.read(&mut chunk).await.unwrap();
        assert_ne!(count, 0, "loopback request ended before its body");
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let headers = std::str::from_utf8(&bytes[..end]).unwrap();
            let len: usize = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            if bytes.len() >= end + 4 + len {
                return serde_json::from_slice(&bytes[end + 4..end + 4 + len]).unwrap();
            }
        }
    }
}

/// A scripted provider: each accepted connection answers with the next
/// scripted response; the last response is reused after the script runs out.
async fn serve(
    listener: TcpListener,
    model: &'static str,
    script: Vec<(&'static str, String)>,
    wires: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
) {
    let mut index = 0usize;
    while let Ok((mut socket, _)) = listener.accept().await {
        let mut method = [0; 1];
        if socket.peek(&mut method).await.unwrap() == 0 {
            continue;
        }
        let (status, mime, body) = if method == *b"G" {
            // A live-probed provider is checked for engine capacity before a
            // rebound request. That probe is not an inference wire record.
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                headers.push(socket.read_u8().await.unwrap());
            }
            assert!(headers.starts_with(b"GET /metrics "));
            let body = format!(
                "vllm:num_requests_running{{model_name=\"{model}\",engine=\"0\"}} 0\nvllm:num_requests_waiting{{model_name=\"{model}\",engine=\"0\"}} 0\n"
            );
            ("200 OK", "text/plain", body)
        } else {
            let wire = read_wire(&mut socket).await;
            wires.send(wire).unwrap();
            let (status, body) = script
                .get(index)
                .cloned()
                .unwrap_or_else(|| script.last().cloned().expect("a scripted answer"));
            index += 1;
            (status, "application/json", body)
        };
        socket
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {mime}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        socket.shutdown().await.unwrap();
    }
}

/// The product output the scripted provider returns: a subject-authored
/// semantic wait, so the retried attempt must also commit through the real
/// parser and the real S1 wait settlement.
const OBSERVING: &str = "继续观察，不作无依据的结论。";

fn wait_body(arguments: serde_json::Value) -> String {
    chat_body(OBSERVING, &[("semantic_wait", arguments)])
}

fn observing_body() -> String {
    wait_body(
        serde_json::json!({"action":"start","condition":"出现足以判断的新证据","max_wait_secs":120}),
    )
}

/// provider 可以在半个标识符后给 stop，只有原 seal 约定的正文结束行能够关闭该回合。
#[tokio::test]
async fn interactive_output_end_survives_reopen_and_pinned_correction() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (tx, mut wires) = tokio::sync::mpsc::unbounded_channel();
    let partial = "[remember] 尚未提交的草稿\n交接记录（56d6";
    let finished = "```text\n[end]\n```\n九本\n[end]\n";
    let response = |content: &str| {
        serde_json::json!({"choices":[{"message":{
        "role":"assistant", "content":content, "reasoning_content":"保留这段思考。\n[end]"
    }, "finish_reason":"stop"}]})
        .to_string()
    };
    let server = tokio::spawn(serve(
        listener,
        "turn-end-fixture",
        vec![
            ("200 OK", response(partial)),
            ("200 OK", response(finished)),
        ],
        tx,
    ));
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint, "turn-end-fixture".into()),
        1,
    )?;
    let worker = tokio::spawn(broker.run());
    let mut subject = state(store.clone(), agent)?
        .with_broker(handle.clone())
        .with_output_end_required(true);
    let input = message("请在正文写下结论");
    admit_web_event(&store, agent, "explicit-end", &input);
    let original = subject.step.step_id;
    let step = super::sealed_preparing_step(&mut subject, std::slice::from_ref(&input), true);
    let sealed = super::super::frozen_input(&store, &step)?;
    super::super::commit_s0(&mut subject, step, &sealed)?;
    assert!(
        execute_step(1, &[], &mut subject, &CancellationToken::new())
            .await?
            .is_none()
    );
    let first = wires.recv().await.unwrap();
    assert!(
        first["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("[end]")
    );
    assert_eq!(subject.head.committed_step_no, 0);
    assert!(store.committed_intents(None, None, 10)?.is_empty());
    assert!(
        store
            .event_disposition_commit(agent, input.event_id)?
            .is_none()
    );
    let retired = store.get_step(&subject.head.branch_id, original)?.unwrap();
    let rejection: ControlOutputRejection = serde_json::from_slice(&super::super::read_sealed(
        &store,
        retired.retry_reason_ref.as_ref().unwrap(),
    )?)?;
    assert_eq!(rejection.error.code, "MODEL_RESULT_INCOMPLETE");
    assert_eq!(
        super::super::read_sealed(&store, retired.model_result_ref.as_ref().unwrap())?,
        partial.as_bytes()
    );
    drop((subject, store));
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    // 重开时实例默认配置已关闭，固定补写仍按原 seal 的结束约定解析。
    let mut subject = state(store.clone(), agent)?.with_broker(handle);
    let fixed = subject.step.step_id;
    assert!(
        execute_step(1, &[], &mut subject, &CancellationToken::new())
            .await?
            .is_some()
    );
    let correction = wires.recv().await.unwrap();
    let messages = correction["messages"].as_array().unwrap();
    assert_eq!(messages[messages.len() - 2]["content"], partial);
    assert!(
        messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("MODEL_RESULT_INCOMPLETE")
    );
    let detail = store.step_inspect(agent, fixed)?.unwrap();
    assert_eq!(
        detail.visible_output.as_deref(),
        Some("```text\n[end]\n```\n九本\n")
    );
    assert_eq!(detail.reasoning.as_deref(), Some("保留这段思考。\n[end]"));
    assert!(store.committed_intents(None, None, 10)?.is_empty());
    server.abort();
    worker.abort();
    Ok(())
}

#[tokio::test]
async fn reasoning_only_reply_controls_are_evidence_not_actions() {
    let (_dir, store, agent) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let reasoning = "只是推演。\n[reply:group:7000001] 这句话留在思考里。";
    let body = serde_json::json!({
        "id": "reasoning-only-fixture",
        "choices": [{"message": {
            "role": "assistant",
            "content": "",
            "reasoning": reasoning,
        }, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 23, "completion_tokens": 11},
    })
    .to_string();
    let complete = serde_json::json!({"choices": [{"message": {
        "role": "assistant", "content": "这是完整的正文。", "reasoning_content": "推理结束。"
    }, "finish_reason": "stop"}]})
    .to_string();
    let server = tokio::spawn(serve(
        listener,
        "reasoning-only-fixture",
        vec![
            ("200 OK", body.clone()),
            ("200 OK", complete.clone()),
            ("200 OK", body.clone()),
            ("200 OK", complete),
        ],
        wires_tx,
    ));
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint, "reasoning-only-fixture".into()),
        1,
    )
    .unwrap();
    let broker_task = tokio::spawn(broker.run());
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let original_step_id = subject.step.step_id;
    let cancel = CancellationToken::new();

    let guidance = message("请给出可见结论");
    admit_web_event(&store, agent, "reasoning-and-body", &guidance);
    assert!(
        execute_step(1, &[guidance], &mut subject, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        wires_rx.recv().await.unwrap()["model"],
        "reasoning-only-fixture"
    );
    assert_eq!(subject.head.committed_step_no, 0);
    assert_eq!(subject.step.state, SubjectStepState::Preparing);
    assert_ne!(subject.step.step_id, original_step_id);
    assert!(store.ready_publications(10).unwrap().is_empty());

    let retired = store
        .get_step(&subject.head.branch_id, original_step_id)
        .unwrap()
        .unwrap();
    assert_eq!(retired.state, SubjectStepState::Retired);
    let visible_ref = retired.model_result_ref.unwrap();
    assert!(
        store
            .cas
            .read_object(&visible_ref.digest)
            .unwrap()
            .is_empty()
    );
    let outcome_ref = retired.model_outcome_ref.unwrap();
    let outcome: SubjectModelOutcome =
        serde_json::from_slice(&store.cas.read_object(&outcome_ref.digest).unwrap()).unwrap();
    assert_eq!(outcome.extract_reasoning().as_deref(), Some(reasoning));
    assert!(outcome.raw_response.contains("[reply:group:7000001]"));
    let rejection: ControlOutputRejection = serde_json::from_slice(
        &store
            .cas
            .read_object(&retired.retry_reason_ref.unwrap().digest)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(rejection.error.code, "MODEL_RESULT_EMPTY");
    assert_eq!(rejection.replacement_step_id, subject.step.step_id);

    let corrected_id = subject.step.step_id;
    execute_step(1, &[], &mut subject, &cancel).await.unwrap();
    let correction_wire = wires_rx.recv().await.unwrap();
    let messages = correction_wire["messages"].as_array().unwrap();
    assert_eq!(messages[messages.len() - 2]["reasoning_content"], reasoning);
    assert!(
        messages[messages.len() - 2]["content"]
            .as_str()
            .unwrap_or("")
            .is_empty()
    );
    assert!(
        messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("MODEL_RESULT_EMPTY")
    );
    let corrected = store.step_inspect(agent, corrected_id).unwrap().unwrap();
    assert_eq!(
        corrected.visible_output.as_deref(),
        Some("这是完整的正文。")
    );
    assert_eq!(corrected.reasoning.as_deref(), Some("推理结束。"));
    assert!(store.ready_publications(10).unwrap().is_empty());

    // 旧版本已封存非空回退文本时，重开后原对象和 R0 尾部仍可查，思考不进入控制解析。
    let (dir, legacy_store, legacy_agent) = fixture();
    let event = message("请补写正文");
    admit_web_event(
        &legacy_store,
        legacy_agent,
        "legacy-reasoning-result",
        &event,
    );
    let mut legacy = state(legacy_store.clone(), legacy_agent).unwrap();
    let step = super::sealed_preparing_step(&mut legacy, &[event], false);
    let sealed = super::super::frozen_input(&legacy_store, &step).unwrap();
    super::super::commit_s0(&mut legacy, step, &sealed).unwrap();
    let old_id = super::record_result_with_response(&legacy_store, &mut legacy, reasoning, &body);
    let old = legacy.step.clone();
    drop(legacy);
    drop(legacy_store);
    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let mut legacy = state(reopened.clone(), legacy_agent).unwrap();
    execute_step(1, &[], &mut legacy, &cancel).await.unwrap();
    let retired = reopened
        .get_step(&legacy.head.branch_id, old_id)
        .unwrap()
        .unwrap();
    assert_eq!(retired.state, SubjectStepState::Retired);
    assert_eq!(retired.input_plan_ref, old.input_plan_ref);
    assert_eq!(retired.model_result_ref, old.model_result_ref);
    assert_eq!(retired.model_outcome_ref, old.model_outcome_ref);
    assert!(reopened.ready_publications(10).unwrap().is_empty());
    let inspect = reopened
        .step_inspect(legacy_agent, old_id)
        .unwrap()
        .unwrap();
    assert_eq!(inspect.visible_output.as_deref(), Some(""));
    assert_eq!(inspect.reasoning.as_deref(), Some(reasoning));

    // 同一原生输出发生在空闲回合时只保留思考，不产生动作，也不消耗纠错。
    let (idle_dir, idle_store, idle_agent) = fixture();
    let mut idle = state(idle_store.clone(), idle_agent)
        .unwrap()
        .with_broker(handle.clone());
    execute_step(1, &[], &mut idle, &cancel).await.unwrap();
    assert_eq!(idle.head.committed_step_no, 1);
    assert!(idle_store.ready_publications(10).unwrap().is_empty());
    let _first_idle_wire = wires_rx.recv().await.unwrap();
    {
        use shenko_context_policy::{HistorySource, ItemKind, StoreHistory, estimate_tokens};
        let history = StoreHistory::new(
            idle_store.clone(),
            EntityId(idle.head.branch_id.0),
            Arc::new(estimate_tokens),
        );
        let leaf = history.leaf_seq().unwrap().unwrap();
        let raw = history
            .read_range(0, leaf)
            .unwrap()
            .into_iter()
            .find(|item| matches!(item.kind, ItemKind::Assistant { .. }))
            .unwrap();
        assert!(raw.text.is_empty());
        let history = history.with_native_reasoning(true);
        let replay = history
            .read_event(raw.at.event_id)
            .unwrap()
            .unwrap();
        assert_eq!(replay.kind, ItemKind::AssistantReasoning);
        assert_eq!(replay.text, reasoning);
        assert_eq!(replay.tokens, estimate_tokens(reasoning));
        assert!(replay.tokens > raw.tokens);
        // An answer found earlier is taken as it is, for exactly the fact and
        // the text that it was found for: no model response is read.
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Fact {
            step_id: EntityId, request_id: EntityId,
            model_result_ref: shenko_types::object::ObjectRef, model_outcome_ref: shenko_types::object::ObjectRef,
        }
        let event = idle_store.branch_history_event(EntityId(idle.head.branch_id.0), raw.at.event_id).unwrap().unwrap();
        let fact: Fact = serde_json::from_str(&event.data).unwrap();
        let fact = shenko_types::object::Digest::blake3(&serde_json::to_vec(&fact).unwrap());
        let rows = rusqlite::Connection::open(idle_dir.join("store.db")).unwrap();
        let found = |fact: &str| {
            rows.execute("INSERT OR REPLACE INTO local_known_reasoning VALUES (?1,?2,?3,1,1,'found earlier')",
                (idle.head.branch_id.0.to_string(), event.seq, fact)).unwrap();
            history.read_range(0, leaf).unwrap().into_iter().find(|item| item.kind == ItemKind::AssistantReasoning).unwrap().text
        };
        assert_eq!(found(&fact.0), "found earlier");
        assert_eq!(found("another fact"), reasoning);
        rows.execute("DELETE FROM local_known_reasoning", []).unwrap();
        let none = idle_store.known_reasoning(&[]).unwrap();
        assert_eq!(idle_store.historical_reasoning_only(&event, "", &none).unwrap().as_deref(), Some(reasoning));
        assert_eq!(idle_store.historical_reasoning_only(&event, "another text", &none).unwrap(), None);
    }
    let next_step = idle.head.next_step_id;
    execute_step(2, &[], &mut idle, &cancel).await.unwrap();
    let wire = wires_rx.recv().await.unwrap();
    assert!(
        wire["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|history| history["role"] == "assistant"
                && history["content"].as_str().unwrap_or("").is_empty()
                && history["reasoning_content"] == reasoning)
    );
    let entry = idle_store
        .step_inspect(idle_agent, next_step)
        .unwrap()
        .unwrap();
    assert_eq!(entry.visible_output.as_deref(), Some("这是完整的正文。"));
    assert_eq!(entry.reasoning.as_deref(), Some("推理结束。"));

    handle.request_stop();
    broker_task.await.unwrap();
    server.abort();
}

/// A recorded provider rejection (429 / capacity) is reconciled inside the
/// running subject instead of ending it: the same sealed step continues under
/// a NEW request identity, the committed S1 still carries the subject's
/// semantic wait, and the original refusal stays durable evidence of the first
/// attempt. R143, RT16, A01.
#[tokio::test]
async fn a_recorded_provider_rejection_continues_the_same_sealed_subject_step() {
    let (_dir, store, agent) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(serve(
        listener,
        "continuation-fixture",
        vec![
            (
                "429 Too Many Requests",
                serde_json::json!({"error": "rate limited"}).to_string(),
            ),
            ("200 OK", observing_body()),
        ],
        wires_tx,
    ));
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint, "continuation-fixture".into()),
        1,
    )
    .unwrap();
    let broker_task = tokio::spawn(broker.run());
    let subject = state(store.clone(), agent).unwrap().with_broker(handle);
    let cancel = CancellationToken::new();
    let loop_task = tokio::spawn(super::super::run_subject_loop(subject, cancel.clone()));

    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let (head, _) = store.load_subject(agent).unwrap();
            if head.committed_step_no >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a recorded provider rejection must not stop the subject loop");
    cancel.cancel();
    let stopped = tokio::time::timeout(Duration::from_secs(10), loop_task)
        .await
        .expect("the subject loop settles at the requested shutdown");
    assert!(
        matches!(&stopped, Ok(Ok(()))),
        "unexpected subject loop end: {stopped:?}"
    );
    server.abort();
    broker_task.abort();

    // The retried attempt is the SAME sealed request projection, not a fresh
    // S0 or a new successor step.
    let first = wires_rx
        .try_recv()
        .expect("the first attempt reached the provider");
    let second = wires_rx
        .try_recv()
        .expect("the retried attempt reached the provider");
    assert_eq!(
        first["messages"], second["messages"],
        "a retry must reuse the sealed request projection"
    );
    assert_eq!(first["model"], second["model"]);

    let (head, successor) = store.load_subject(agent).unwrap();
    let wait = store
        .semantic_wait(agent)
        .unwrap()
        .expect("the committed S1 created the durable wait");
    assert!(wait.is_active());
    let step = store
        .get_step(&head.branch_id, wait.created_step_id)
        .unwrap()
        .expect("the wait names the step that decided it");
    assert_eq!(step.step_no, 1);
    assert_eq!(step.state, SubjectStepState::Committed);
    assert_eq!(
        successor.step_no,
        head.committed_step_no + 1,
        "the head advanced to the one registered successor"
    );

    let evidence: SubjectRetryEvidence = serde_json::from_slice(
        &store
            .cas
            .read_object(
                &step
                    .retry_reason_ref
                    .as_ref()
                    .expect("the committed step keeps its refusal evidence")
                    .digest,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        evidence.fact,
        InferenceRetryFact::ProviderRejected { http_status: 429 }
    ));
    assert_ne!(
        Some(evidence.request_id),
        step.active_request_id,
        "the retry is a new request identity, never a replay of the spent one"
    );
    assert_eq!(
        store
            .subject_request_attempts_for_step(agent, step.step_id)
            .unwrap()
            .len(),
        2,
        "one armed attempt per request identity"
    );
    assert!(wait.deadline_at - wait.started_at <= chrono::TimeDelta::seconds(600));
    assert!(matches!(
        store
            .semantic_wait_receipt(step.step_id)
            .unwrap()
            .expect("the committed step has its exact wait receipt")
            .outcome,
        SemanticWaitOutcome::Started
    ));

    // The degradation is a durable fact the subject can read, not a
    // stderr warning only.
    let history = store
        .session_events_range(EntityId(head.branch_id.0), 0, i64::MAX)
        .unwrap();
    assert!(
        history.iter().any(|event| {
            let data: serde_json::Value = serde_json::from_str(&event.data).unwrap_or_default();
            data.get("kind").and_then(|value| value.as_str()) == Some("subject_retry")
        }),
        "the retry is visible as a runtime fact"
    );
    let errors = store.recent_runtime_errors(agent, 20).unwrap();
    let settlement = errors
        .iter()
        .find(|error| error.kind.as_deref() == Some("subject_retry_settled"))
        .expect("a real CommitRef settles the retry as committed");
    assert_eq!(settlement.extra.as_ref().unwrap()["outcome"], "committed");
    assert!(
        settlement.extra.as_ref().unwrap()["successor_produced"]
            .as_bool()
            .expect("successor_produced is a boolean")
    );
    let step_id = step.step_id.to_string();
    assert_eq!(
        settlement.extra.as_ref().unwrap()["step_id"].as_str(),
        Some(step_id.as_str())
    );
    let commit_ref = step
        .commit_ref
        .expect("the committed step keeps its CommitRef")
        .to_string();
    assert_eq!(
        settlement.extra.as_ref().unwrap()["commit_ref"].as_str(),
        Some(commit_ref.as_str())
    );
    assert!(
        errors.iter().all(|error| {
            !matches!(error.kind.as_deref(), Some("subject_retry_uncommitted" | "subject_retry_unconfirmed"))
        }),
        "a committed retry must not also be reported as uncommitted or unconfirmed: {errors:?}"
    );
}

/// 重试请求已经到达 provider 后，在终态响应前取消属于未提交退出。
/// 实时循环不能把它记成 settled，也不能从旧 head 凭空造出 successor。
#[tokio::test]
async fn cancelling_an_inflight_retry_records_uncommitted_without_a_successor() {
    let (_dir, store, agent) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let (second_started_tx, second_started_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        let first_wire = read_wire(&mut first).await;
        let rejection = serde_json::json!({"error": "rate limited"}).to_string();
        first
            .write_all(
                format!(
                    "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    rejection.len(), rejection
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        first.shutdown().await.unwrap();
        wires_tx.send(first_wire).unwrap();

        let (mut second, _) = listener.accept().await.unwrap();
        let wire = read_wire(&mut second).await;
        wires_tx.send(wire).unwrap();
        second_started_tx.send(()).unwrap();
        // 让请求保持在飞行中，直到 subject 取消；不交付任何 provider 终态。
        std::future::pending::<()>().await;
    });
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint, "cancel-retry-fixture".into()),
        1,
    )
    .unwrap();
    let broker_task = tokio::spawn(broker.run());
    let subject = state(store.clone(), agent).unwrap().with_broker(handle);
    let cancel = CancellationToken::new();
    let loop_task = tokio::spawn(super::super::run_subject_loop(subject, cancel.clone()));

    let first = tokio::time::timeout(Duration::from_secs(20), wires_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(20), wires_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second["messages"], first["messages"]);
    second_started_rx.await.unwrap();
    cancel.cancel();
    let stopped = tokio::time::timeout(Duration::from_secs(20), loop_task)
        .await
        .expect("the cancelled retry stops promptly");
    assert!(matches!(&stopped, Ok(Ok(()))), "unexpected loop end: {stopped:?}");
    server.abort();
    broker_task.abort();

    let (head, step) = store.load_subject(agent).unwrap();
    assert_eq!(head.committed_step_no, 0);
    assert!(head.committed_step_id.is_none(), "cancellation invented a successor");
    assert_eq!(step.step_no, 1);
    assert_eq!(step.state, SubjectStepState::AwaitingModel);
    assert!(step.commit_ref.is_none());
    assert_eq!(store.subject_request_attempts_for_step(agent, step.step_id).unwrap().len(), 2);
    assert!(store.ready_publications(10).unwrap().is_empty());
    let errors = store.recent_runtime_errors(agent, 20).unwrap();
    let settlement = errors
        .iter()
        .find(|error| error.kind.as_deref() == Some("subject_retry_uncommitted"))
        .expect("the retry's uncommitted end is durable");
    assert_eq!(settlement.extra.as_ref().unwrap()["outcome"], "uncommitted");
    assert!(
        !settlement.extra.as_ref().unwrap()["successor_produced"]
            .as_bool()
            .expect("successor_produced is a boolean")
    );
    assert!(settlement.extra.as_ref().unwrap()["commit_ref"].is_null());
    let step_id = step.step_id.to_string();
    assert_eq!(
        settlement.extra.as_ref().unwrap()["step_id"].as_str(),
        Some(step_id.as_str())
    );
    assert!(settlement.message.contains("No successor was produced"));
    assert!(
        errors.iter().all(|error| {
            !matches!(error.kind.as_deref(), Some("subject_retry_settled" | "subject_retry_unconfirmed"))
        }),
        "cancellation is not a committed or unconfirmed settlement: {errors:?}"
    );
}

/// A refused credential stops the running loop: it is not re-dispatched at once
/// and does not advance the head. The recorded fact lets the supervisor try the
/// same step again after a repair or its backoff.
#[tokio::test]
async fn a_refused_credential_stops_the_loop_and_leaves_evidence_for_a_later_retry() {
    let (_dir, store, agent) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(serve(
        listener,
        "continuation-fixture",
        vec![(
            "401 Unauthorized",
            serde_json::json!({"error": "invalid api key"}).to_string(),
        )],
        wires_tx,
    ));
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint, "continuation-fixture".into()),
        1,
    )
    .unwrap();
    let broker_task = tokio::spawn(broker.run());
    let subject = state(store.clone(), agent).unwrap().with_broker(handle);
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        super::super::run_subject_loop(subject, CancellationToken::new()),
    )
    .await
    .expect("a non-retryable refusal stops the loop");
    assert!(
        outcome
            .expect_err("a refusal is not a continuation")
            .to_string()
            .contains("PROVIDER_REJECTED")
    );
    server.abort();
    broker_task.abort();

    let (head, step) = store.load_subject(agent).unwrap();
    assert_eq!(head.committed_step_no, 0);
    assert_eq!(step.state, SubjectStepState::RetryPending);
    let evidence: SubjectRetryEvidence = serde_json::from_slice(
        &store.cas.read_object(&step.retry_reason_ref.as_ref().unwrap().digest).unwrap()).unwrap();
    assert!(evidence.awaits_repair() && evidence.permits_retry(step.active_request_id));
    wires_rx
        .try_recv()
        .expect("the refusal reached the provider");
    assert!(
        wires_rx.try_recv().is_err(),
        "a refused credential is not tried again at once"
    );
}

/// The subject's own semantic wait is a continuation, not a wake-up: with NO
/// input at all the same serial loop keeps asking the same model, every
/// continuance preserves the one fixed deadline, and a process restart takes
/// over the same wait record instead of restarting its 600s budget.
/// R143, RT16.
#[tokio::test]
async fn the_loop_keeps_polling_an_active_semantic_wait_and_a_restart_keeps_its_deadline() {
    let (dir, store, agent) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, _wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let continuing = wait_body(serde_json::json!({"action":"continue"}));
    let server = tokio::spawn(serve(
        listener,
        "continuation-fixture",
        vec![("200 OK", observing_body()), ("200 OK", continuing)],
        wires_tx,
    ));
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint, "continuation-fixture".into()),
        1,
    )
    .unwrap();
    let broker_task = tokio::spawn(broker.run());
    // The inbox stays empty for the whole run: every step below is produced by
    // the subject continuing itself, not by an incoming event.
    let subject = state(store.clone(), agent).unwrap().with_broker(handle);
    let cancel = CancellationToken::new();
    let loop_task = tokio::spawn(super::super::run_subject_loop(subject, cancel.clone()));

    let mut first_observation = None;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let (head, _) = store.load_subject(agent).unwrap();
            if head.committed_step_no >= 1 && first_observation.is_none() {
                first_observation = store.semantic_wait(agent).unwrap();
            }
            if head.committed_step_no >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the subject keeps polling an active semantic wait without new input");
    let (head, _) = store.load_subject(agent).unwrap();
    let wait = store
        .semantic_wait(agent)
        .unwrap()
        .expect("the wait is durable");
    assert!(wait.is_active());
    let first = first_observation.expect("the wait was observable after the first committed step");
    assert_eq!(
        first.wait_id, wait.wait_id,
        "polling never mints a second wait"
    );
    assert_eq!(
        first.started_at, wait.started_at,
        "polling never restarts the wait"
    );
    assert_eq!(
        first.deadline_at, wait.deadline_at,
        "polling never renews the deadline"
    );
    assert_eq!(
        wait.deadline_at - wait.started_at,
        chrono::TimeDelta::seconds(120),
        "the deadline is the duration the subject chose, fixed once",
    );
    let steps = store.sealed_subject_steps(&head.branch_id).unwrap();
    let receipts: Vec<SemanticWaitReceipt> = steps
        .iter()
        .filter_map(|step| store.semantic_wait_receipt(step.step_id).unwrap())
        .collect();
    assert!(
        receipts
            .iter()
            .any(|receipt| matches!(receipt.outcome, SemanticWaitOutcome::Continued)),
        "a later step must continue the same wait: {receipts:?}"
    );
    assert_eq!(
        receipts
            .iter()
            .filter(|receipt| matches!(receipt.outcome, SemanticWaitOutcome::Started))
            .count(),
        1,
        "no step may start a second wait over an active one: {receipts:?}"
    );
    assert!(receipts.iter().all(|receipt| {
        receipt
            .wait
            .as_ref()
            .is_none_or(|record| record.deadline_at == wait.deadline_at)
    }));

    // Stop at a planned boundary, then take over the same installation.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (_, step) = store.load_subject(agent).unwrap();
            if step.state == SubjectStepState::Planned {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the loop settles at a planned boundary");
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), loop_task).await;
    server.abort();
    broker_task.abort();
    drop(store);

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let recovered = state(reopened, agent).unwrap();
    let taken_over = recovered
        .semantic_wait
        .clone()
        .expect("the active wait survives the restart");
    assert_eq!(taken_over.wait_id, wait.wait_id);
    assert_eq!(taken_over.started_at, wait.started_at);
    assert_eq!(taken_over.deadline_at, wait.deadline_at);
    assert!(taken_over.is_active());
}

/// A human-requested pause must actually stop inference. A retry boundary has
/// no in-flight model request, so the loop stops there with the retry evidence
/// intact instead of continuing to re-attempt under the requested pause.
#[tokio::test]
async fn a_requested_pause_is_honoured_at_a_retry_boundary() {
    let (_dir, store, agent) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(serve(
        listener,
        "continuation-fixture",
        vec![(
            "429 Too Many Requests",
            serde_json::json!({"error": "rate limited"}).to_string(),
        )],
        wires_tx,
    ));
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint, "continuation-fixture".into()),
        1,
    )
    .unwrap();
    let broker_task = tokio::spawn(broker.run());
    let subject = state(store.clone(), agent).unwrap().with_broker(handle);
    let loop_task = tokio::spawn(super::super::run_subject_loop(
        subject,
        CancellationToken::new(),
    ));
    tokio::time::timeout(Duration::from_secs(20), wires_rx.recv())
        .await
        .expect("the first attempt reaches the provider")
        .expect("the scripted provider observes a request");
    store
        .request_subject_quiesce(agent, EntityId::new())
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(20), loop_task)
        .await
        .expect("a requested pause must stop the retrying subject");
    assert!(outcome.expect("the loop task did not panic").is_err());
    server.abort();
    broker_task.abort();

    let (_, step) = store.load_subject(agent).unwrap();
    assert_eq!(step.state, SubjectStepState::RetryPending);
    assert!(step.retry_reason_ref.is_some(), "the refusal stays durable");
    let open = store
        .open_subject_quiesce(agent)
        .unwrap()
        .expect("the requested pause is still open, never silently cleared");
    assert_eq!(
        open.state,
        shenko_store::runtime_boundary::SubjectQuiesceState::Requested
    );
    // The pause is honoured at a boundary: no unbounded retry streak happened.
    let mut extra = 0;
    while wires_rx.try_recv().is_ok() {
        extra += 1;
    }
    assert!(
        extra <= 2,
        "the pause must bound the retry streak, saw {extra} extra attempts"
    );
}

fn preseal_policy() -> shenko_quota::QuotaPolicy {
    use shenko_quota::*;
    QuotaPolicy {
        policy_id: EntityId::new(),
        revision: 1,
        profiles: vec![
            ModelProfile {
                profile_id: "alternate".into(),
                model_ref: "quota-alternate".into(),
                local: false,
                cost_per_request: vec![WindowCost {
                    window: WindowRef {
                        provider_id: "wire-fixture".into(),
                        account_scope_ref: "preseal-quota".into(),
                        window_key: "requests".into(),
                    },
                    unit: "requests".into(),
                    amount: Range::point(1.0).unwrap(),
                }],
                effort_levels: Vec::new(),
                max_output_tokens: None,
            },
            ModelProfile {
                profile_id: "configured".into(),
                model_ref: "configured-fixed".into(),
                local: true,
                cost_per_request: Vec::new(),
                effort_levels: Vec::new(),
                max_output_tokens: None,
            },
        ],
        assumptions: Vec::new(),
        min_progress_per_hour: 0.0,
        switching_hysteresis: 0.0,
        // This fixture explicitly authorizes unknown quota. No synthetic
        // balance is recorded, and the real durable send is still charged.
        on_unknown: UnknownQuota::Admit,
        allow_overage: false,
        spending_authority_ref: None,
        decision_ttl: chrono::Duration::minutes(5),
        observation_sources: Vec::new(),
        objective: PolicyObjective::Balanced,
        target_utilization_range: None,
        planning_horizon: None,
        emergency_reserve_by_window: Vec::new(),
        uncertainty_margin: None,
        admission_pacing: AdmissionPacing::default(),
    }
}

/// Real provider metadata and generation HTTP, with the terminal response
/// held until the original subject waiter has gone away.
async fn serve_preseal_selection(
    listener: TcpListener,
    wire: tokio::sync::oneshot::Sender<serde_json::Value>,
    release: tokio::sync::oneshot::Receiver<()>,
) {
    let (mut metadata, _) = listener.accept().await.unwrap();
    let mut headers = Vec::new();
    while !headers.windows(4).any(|part| part == b"\r\n\r\n") {
        let mut buffer = [0_u8; 4096];
        let count = metadata.read(&mut buffer).await.unwrap();
        assert_ne!(count, 0, "metadata read ended before its headers");
        headers.extend_from_slice(&buffer[..count]);
    }
    assert!(
        std::str::from_utf8(&headers)
            .unwrap()
            .starts_with("GET /v1/models HTTP/1.1\r\n")
    );
    let body = serde_json::json!({"data": [
        {"id": "configured-fixed", "max_model_len": 1},
        {"id": "quota-alternate", "max_model_len": 32768}
    ]})
    .to_string();
    metadata.write_all(format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len(),
    ).as_bytes()).await.unwrap();
    metadata.shutdown().await.unwrap();
    let (mut generation, _) = listener.accept().await.unwrap();
    wire.send(read_wire(&mut generation).await).unwrap();
    release.await.unwrap();
    let body = observing_body();
    generation.write_all(format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len(),
    ).as_bytes()).await.unwrap();
    generation.shutdown().await.unwrap();
}

/// The configured model cannot fit even its output reservation. Only selecting
/// the alternate installed provider before context preparation can reach this
/// wire. A cancelled waiter, changed policy and withdrawn alternate runtime
/// then force reopen to use the original terminal receipt and exact S0.
#[tokio::test]
async fn quota_selection_prepares_alternate_model_and_reopens_original_seal() {
    use shenko_broker::{
        admission::CapacityProvenance,
        native_provider::NativeBackendProvider,
        profile::native_backends,
        registry::ProviderRegistry,
        resource::{ResourceDomain, ResourceDomainIdentity},
    };
    let (dir, store, agent) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wire_tx, wire_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve_preseal_selection(listener, wire_tx, release_rx));
    let configured =
        LocalModelProvider::new("http://127.0.0.1:1".into(), "configured-fixed".into())
            .with_resource_domain("quota-selection", None);
    let configured_binding = configured.binding();
    // Strata's actual HTTP provider has one metadata read and no assumed
    // metrics endpoint. This fixture claims no physical KV capability.
    let alternate = NativeBackendProvider::new(
        native_backends::strata(&endpoint, "quota-alternate", "quota-selection"),
        None,
    )
    .unwrap();
    let selected_binding = shenko_broker::registry::ProviderRuntime::binding(&alternate);
    let registry = Arc::new(ProviderRegistry::new());
    registry.install(Arc::new(configured.clone()));
    let alternate_epoch = registry.install(Arc::new(alternate));
    let domain = ResourceDomain::new(
        ResourceDomainIdentity {
            domain_id: "quota-selection".into(),
            engine_identity: "quota-selection-fixture".into(),
            engine_incarnation: None,
            epoch: 1,
        },
        1,
        CapacityProvenance::Unknown,
        None,
        CapacityProvenance::Unknown,
    );
    let (runner, handle) = Broker::with_registry(registry.clone(), domain).unwrap();
    let broker_task = tokio::spawn(runner.run());
    let mut policy = preseal_policy();
    store
        .record_quota_policy(&policy, chrono::Utc::now())
        .unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone())
        .with_model_capabilities(Some(ProviderCapabilities {
            binding: configured_binding.clone(),
            max_context_tokens: Some(1),
            vision: None,
        }));
    subject.max_tokens = Some(73);
    let step_id = subject.step.step_id;
    let cancel = CancellationToken::new();
    let mut execution = Box::pin(execute_step(1, &[], &mut subject, &cancel));
    let wire = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::select! {
            _result = &mut execution => panic!("subject ended before the alternate wire: {_result:?}"),
            _wire = wire_rx => _wire.expect("the real provider observed the request"),
        }
    }).await.expect("selection and context preparation must reach the alternate provider");
    cancel.cancel();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), &mut execution)
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    drop(execution);
    assert_eq!(subject.step.state, SubjectStepState::AwaitingModel);
    assert_eq!(
        subject.broker.as_ref().unwrap().binding(),
        &configured_binding,
        "routing does not replace the configured broker or its recovery registry"
    );
    let seal = subject.step.input_plan_ref.clone().unwrap();
    let sealed_bytes = store.cas.read_object(&seal.digest).unwrap();
    let input = super::super::frozen_input(&store, &subject.step).unwrap();
    assert_eq!(Digest::blake3(&sealed_bytes), seal.digest);
    assert_eq!(input.provider_binding.as_ref(), Some(&selected_binding));
    assert_eq!(
        input.provider_selection.binding.as_ref(),
        Some(&selected_binding)
    );
    let selection = input.provider_selection.quota.as_ref().unwrap();
    assert_eq!(selection.profile_id, "alternate");
    assert_eq!(selection.policy_id, policy.policy_id);
    assert_eq!(selection.policy_revision, policy.revision);
    assert_eq!(
        selection.policy_digest,
        shenko_quota::policy_digest(&policy).unwrap()
    );
    assert_ne!(selection.decision_id, EntityId::nil());
    let caps = input.context.capabilities.as_ref().unwrap();
    assert_eq!(caps.binding, selected_binding);
    assert_eq!(
        caps.max_context_tokens,
        Some(32768),
        "metadata must select the exact model card"
    );
    assert_eq!(input.payload.max_tokens, Some(73));
    assert_eq!(input.context.reserved_output_tokens, 73);
    assert!(
        input.context.budget_input_tokens.unwrap() + input.context.reserved_output_tokens <= 32768
    );
    let (generation, profile) = subject
        .context_registry
        .ledger()
        .model_profile()
        .unwrap()
        .unwrap();
    assert_eq!(generation, input.context.source.model_generation);
    assert_eq!(profile, input.context.profile_digest.0);
    assert_eq!(wire["model"], "quota-alternate");
    assert_eq!(wire["max_tokens"], 73);
    let mut expected_messages = Vec::new();
    if !input.payload.system_prompt.is_empty() {
        expected_messages
            .push(serde_json::json!({"role":"system", "content":input.payload.system_prompt}));
    }
    for message in &input.payload.messages {
        let text = message
            .parts
            .iter()
            .map(|part| match part {
                InferencePart::Text { text } => text.as_str(),
                _ => panic!("the fixture has no image parts"),
            })
            .collect::<String>();
        expected_messages.push(serde_json::json!({"role":message.role, "content":text}));
    }
    assert_eq!(wire["messages"], serde_json::json!(expected_messages));
    let original = store
        .subject_request_attempt(input.request_id)
        .unwrap()
        .unwrap();
    assert_eq!(original.input_plan_ref, seal);
    assert_eq!(original.state, SubjectRequestState::Dispatched);
    let send = original.send_id.unwrap();
    let admission = store
        .quota_pacer()
        .unwrap()
        .reservation(&send)
        .unwrap()
        .admission
        .clone();
    assert_eq!(admission.profile_id.as_deref(), Some("alternate"));
    assert_eq!(
        handle.active_count(),
        1,
        "cancelling the waiter keeps the original physical owner"
    );

    policy.revision += 1;
    policy.profiles[0].effort_levels = vec![shenko_quota::EffortLevel {
        effort: "unmapped-effort".into(),
        cost_per_request: policy.profiles[0].cost_per_request.clone(),
    }];
    store
        .record_quota_policy(&policy, chrono::Utc::now())
        .unwrap();
    // 等待者已取消时先持久记录 Unknown，真实 HTTP 应答稍后由原 sink 落账。
    receipt(
        &subject,
        &original,
        InferenceStatus::Failed,
        TerminationKind::Unknown,
    );
    let first_receipt = store
        .subject_request_attempt(input.request_id)
        .unwrap()
        .unwrap()
        .terminal
        .unwrap();
    release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if store
                .subject_request_attempt(input.request_id)
                .unwrap()
                .unwrap()
                .resolved_terminal
                .is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the original sink persists the late terminal without its waiter");
    let resolved = store
        .subject_request_attempt(input.request_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        resolved.terminal.as_ref().unwrap().recorded_commit,
        first_receipt.recorded_commit
    );
    assert_eq!(
        resolved.terminal.as_ref().unwrap().result_ref,
        first_receipt.result_ref
    );
    let terminal = resolved.resolved_terminal.unwrap();
    assert_ne!(terminal.recorded_commit, first_receipt.recorded_commit);
    assert_eq!(
        store
            .record_subject_request_terminal(input.request_id, &terminal)
            .unwrap(),
        terminal.recorded_commit
    );
    let result: InferenceResult = serde_json::from_slice(
        &store
            .cas
            .read_object(&terminal.result_ref.as_ref().unwrap().digest)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(result.effective.provider_binding, selected_binding);
    assert_eq!(result.effective.max_tokens, Some(73));
    handle.request_stop();
    tokio::time::timeout(Duration::from_secs(5), broker_task)
        .await
        .unwrap()
        .unwrap();
    assert!(registry.uninstall(selected_binding.profile_id(), alternate_epoch));
    drop((subject, store, handle, registry));

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let (_runner, handle) = Broker::with_local_provider(configured, 1).unwrap();
    assert!(!handle.serves_model("quota-alternate"));
    super::super::restore_inference_accounting(&reopened, agent, &handle).unwrap();
    let mut resumed = state(reopened.clone(), agent)
        .unwrap()
        .with_broker(handle.clone())
        .with_model_capabilities(Some(ProviderCapabilities {
            binding: configured_binding,
            max_context_tokens: Some(1),
            vision: None,
        }));
    resumed.max_tokens = Some(999);
    assert!(
        tokio::time::timeout(
            Duration::from_secs(5),
            execute_step(1, &[], &mut resumed, &CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap()
        .is_some()
    );
    let committed = reopened
        .get_step(&resumed.head.branch_id, step_id)
        .unwrap()
        .unwrap();
    assert_eq!(committed.state, SubjectStepState::Committed);
    assert_eq!(committed.active_request_id, Some(input.request_id));
    assert_eq!(committed.input_plan_ref.as_ref(), Some(&seal));
    assert_eq!(
        reopened.cas.read_object(&seal.digest).unwrap(),
        sealed_bytes
    );
    assert_eq!(
        reopened
            .subject_request_attempts_for_step(agent, step_id)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(reopened.quota_send_ids(input.request_id).unwrap().len(), 1);
    assert_eq!(
        reopened
            .quota_pacer()
            .unwrap()
            .reservation(&send)
            .unwrap()
            .admission,
        admission
    );
    assert_eq!(handle.active_count(), 0);
    assert_eq!(resumed.head.committed_step_no, 1);
    assert_eq!(resumed.step.step_no, 2);
}

#[tokio::test]
async fn quota_named_effort_refuses_fresh_subject_before_s0_or_send() {
    let (_dir, store, agent) = fixture();
    let (_runner, handle) = Broker::with_anthropic_provider(
        shenko_broker::provider::AnthropicProvider::with_endpoint(
            "quota-effort-fixture".into(),
            "http://127.0.0.1:1".into(),
            "configured-fixed",
        ),
        1,
    )
    .unwrap();
    let mut policy = preseal_policy();
    policy.profiles.truncate(1);
    policy.profiles[0].effort_levels = vec![shenko_quota::EffortLevel {
        effort: "unmapped-effort".into(),
        cost_per_request: policy.profiles[0].cost_per_request.clone(),
    }];
    store
        .record_quota_policy(&policy, chrono::Utc::now())
        .unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let error = execute_step(1, &[], &mut subject, &CancellationToken::new())
        .await
        .unwrap_err();
    let shenko_types::error::ShenkoError::Protocol(error) = error else {
        panic!("named effort must return a typed semantic-binding refusal");
    };
    assert_eq!(error.code, "QUOTA_EFFORT_BINDING_UNSUPPORTED");
    let (_, step) = store.load_subject(agent).unwrap();
    assert_eq!(step.state, SubjectStepState::Planned);
    assert!(step.input_plan_ref.is_none());
    assert!(
        store
            .subject_request_attempts_for_step(agent, step.step_id)
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.quota_pacer().unwrap().reservations().count(), 0);
    assert!(
        store
            .quota_attempts("wire-fixture", "preseal-quota")
            .unwrap()
            .is_empty()
    );
    assert_eq!(handle.active_count(), 0);
}

/// Script only provider replies; exercise the production metadata/HTTP,
/// receipt, S0/S1 and parser paths. Metadata reads are not counted as sends.
async fn serve_wait_routes(
    listener: TcpListener,
    replies: Vec<String>,
    wires: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
) {
    let mut index = 0;
    while let Ok((mut socket, _)) = listener.accept().await {
        let mut bytes = Vec::new();
        let end = loop {
            let mut chunk = [0_u8; 4096];
            let count = socket.read(&mut chunk).await.unwrap();
            assert_ne!(count, 0, "provider request ended before its headers");
            bytes.extend_from_slice(&chunk[..count]);
            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                break end;
            }
        };
        let headers = std::str::from_utf8(&bytes[..end]).unwrap().to_owned();
        let (status, body) = if headers.starts_with("GET /v1/models ") {
            (
                "200 OK",
                serde_json::json!({"data": [
                    {"id":"configured-fixed", "max_model_len":32768},
                    {"id":"quota-alternate", "max_model_len":32768},
                ]})
                .to_string(),
            )
        } else if headers.starts_with("GET /metrics ") {
            ("404 Not Found", "{}".into())
        } else {
            assert!(headers.starts_with("POST /v1/chat/completions "));
            let len: usize = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            while bytes.len() < end + 4 + len {
                let mut chunk = [0_u8; 4096];
                let count = socket.read(&mut chunk).await.unwrap();
                assert_ne!(count, 0, "provider request ended before its body");
                bytes.extend_from_slice(&chunk[..count]);
            }
            wires
                .send(serde_json::from_slice(&bytes[end + 4..end + 4 + len]).unwrap())
                .unwrap();
            let body = replies
                .get(index)
                .unwrap_or_else(|| replies.last().unwrap())
                .clone();
            index += 1;
            ("200 OK", body)
        };
        socket.write_all(format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len(),
        ).as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn quota_policy_change_and_reopen_preserve_active_wait_until_subject_ends_it() {
    use shenko_broker::{
        admission::CapacityProvenance,
        native_provider::NativeBackendProvider,
        profile::native_backends,
        registry::ProviderRegistry,
        resource::{ResourceDomain, ResourceDomainIdentity},
    };
    let (dir, store, agent) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let event = super::message("等待的结果到了，请继续处理这条新消息。");
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(serve_wait_routes(
        listener,
        vec![
            wait_body(
                serde_json::json!({"action":"start", "condition":"出现新证据", "max_wait_secs":600}),
            ),
            wait_body(serde_json::json!({"action":"continue"})),
            chat_body(
                "新证据已经到达。",
                &[
                    (
                        "semantic_wait",
                        serde_json::json!({"action":"end", "reason":"新证据已经到达"}),
                    ),
                    (
                        "dispose",
                        serde_json::json!({"event_id":event.event_id, "disposition":"acknowledged"}),
                    ),
                ],
            ),
            chat_body("继续处理后续工作。", &[]),
        ],
        wires_tx,
    ));
    let configured = LocalModelProvider::new(endpoint.clone(), "configured-fixed".into())
        .with_resource_domain("wait-routing", None);
    let original_binding = configured.binding();
    let alternate = NativeBackendProvider::new(
        native_backends::strata(&endpoint, "quota-alternate", "wait-routing"),
        None,
    )
    .unwrap();
    let alternate_binding = shenko_broker::registry::ProviderRuntime::binding(&alternate);
    let registry = Arc::new(ProviderRegistry::new());
    let original_epoch = registry.install(Arc::new(configured.clone()));
    registry.install(Arc::new(alternate));
    let domain = ResourceDomain::new(
        ResourceDomainIdentity {
            domain_id: "wait-routing".into(),
            engine_identity: "wait-routing-fixture".into(),
            engine_incarnation: None,
            epoch: 1,
        },
        1,
        CapacityProvenance::Unknown,
        None,
        CapacityProvenance::Unknown,
    );
    let (runner, handle) = Broker::with_registry(registry.clone(), domain.clone()).unwrap();
    let broker_task = tokio::spawn(runner.run());
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let cancel = CancellationToken::new();
    execute_step(1, &[], &mut subject, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wires_rx.recv().await.unwrap()["model"], "configured-fixed");
    let original_wait = store.semantic_wait(agent).unwrap().unwrap();
    assert!(original_wait.is_active());

    // The current policy would normally choose the other installed provider.
    let mut policy = preseal_policy();
    policy.profiles[1].max_output_tokens = std::num::NonZeroU32::new(96);
    store
        .record_quota_policy(&policy, chrono::Utc::now())
        .unwrap();
    let candidate = crate::quota_gate::select_quota_route(
        &store,
        Some(&handle),
        &cancel,
        &subject.quota_strategies,
        crate::quota_gate::QuotaRouteOwner::Subject {
            agent,
            allow_rebind: true,
        },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(candidate.broker.unwrap().binding(), &alternate_binding);
    let continued_step = subject.step.step_id;
    execute_step(2, &[], &mut subject, &cancel)
        .await
        .unwrap()
        .unwrap();
    let wire = wires_rx.recv().await.unwrap();
    assert_eq!(wire["model"], "configured-fixed");
    assert_eq!(wire["max_tokens"], 96);
    let continued_wait = store.semantic_wait(agent).unwrap().unwrap();
    assert_eq!(continued_wait.wait_id, original_wait.wait_id);
    assert_eq!(continued_wait.started_at, original_wait.started_at);
    assert_eq!(continued_wait.deadline_at, original_wait.deadline_at);
    let attempt = store
        .subject_request_attempts_for_step(agent, continued_step)
        .unwrap()
        .pop()
        .unwrap();
    let admission = store
        .quota_pacer()
        .unwrap()
        .reservation(&attempt.send_id.unwrap())
        .unwrap()
        .admission
        .clone();
    assert_eq!(
        admission.profile_id.as_deref(),
        Some("configured"),
        "the pinned wait still passes quota admission"
    );
    let input = super::super::frozen_input(
        &store,
        &store
            .get_step(&subject.head.branch_id, continued_step)
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(input.provider_binding.as_ref(), Some(&original_binding));
    assert_eq!(input.context.reserved_output_tokens, 96);
    assert_eq!(
        input.semantic_wait.as_ref().unwrap().deadline_at,
        original_wait.deadline_at
    );
    handle.request_stop();
    broker_task.await.unwrap();
    drop((subject, store, handle));

    // Reopen with the alternate default. A withdrawn original must not turn
    // into silent fallback, a new wait, a send or a forged spending receipt.
    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    assert!(registry.uninstall(original_binding.profile_id(), original_epoch));
    let (runner, handle) = Broker::with_registry(registry.clone(), domain).unwrap();
    let handle = handle.for_binding(&alternate_binding).unwrap();
    let broker_task = tokio::spawn(runner.run());
    let mut resumed = state(reopened.clone(), agent)
        .unwrap()
        .with_broker(handle.clone())
        .with_model_capabilities(Some(ProviderCapabilities {
            binding: alternate_binding.clone(),
            max_context_tokens: Some(32768),
            vision: None,
        }));
    let stopped_step = resumed.step.step_id;
    let error = execute_step(3, std::slice::from_ref(&event), &mut resumed, &cancel)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("semantic wait original provider is unavailable")
    );
    assert_eq!(resumed.step.state, SubjectStepState::Planned);
    assert!(resumed.step.input_plan_ref.is_none());
    assert!(
        reopened
            .subject_request_attempts_for_step(agent, stopped_step)
            .unwrap()
            .is_empty()
    );
    assert!(
        wires_rx.try_recv().is_err(),
        "withdrawal cannot dispatch through the replacement"
    );
    let waiting = reopened.semantic_wait(agent).unwrap().unwrap();
    assert_eq!(waiting.wait_id, original_wait.wait_id);
    assert_eq!(waiting.deadline_at, original_wait.deadline_at);

    registry.install(Arc::new(configured));
    execute_step(3, std::slice::from_ref(&event), &mut resumed, &cancel)
        .await
        .unwrap()
        .unwrap();
    let wire = wires_rx.recv().await.unwrap();
    assert_eq!(wire["model"], "configured-fixed");
    assert_eq!(wire["max_tokens"], 96);
    assert!(wire["messages"].to_string().contains("等待的结果到了"));
    assert!(
        reopened
            .event_disposition_commit(agent, event.event_id)
            .unwrap()
            .is_some()
    );
    let ended = reopened.semantic_wait(agent).unwrap().unwrap();
    assert!(matches!(ended.status, SemanticWaitStatus::Ended { .. }));
    assert_eq!(ended.deadline_at, original_wait.deadline_at);
    execute_step(4, &[], &mut resumed, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wires_rx.recv().await.unwrap()["model"], "quota-alternate");
    assert_eq!(resumed.head.committed_step_no, 4);
    handle.request_stop();
    broker_task.await.unwrap();
    server.abort();
}

#[tokio::test]
async fn expired_wait_does_not_pin_a_reopened_subject_to_its_missing_original_model() {
    let (dir, store, agent) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(serve_wait_routes(
        listener,
        vec![
            wait_body(
                serde_json::json!({"action":"start", "condition":"等待短时观察", "max_wait_secs":1}),
            ),
            chat_body("等待已经失效，继续正常工作。", &[]),
        ],
        wires_tx,
    ));
    let (runner, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "configured-fixed".into()),
        1,
    )
    .unwrap();
    let broker_task = tokio::spawn(runner.run());
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    execute_step(1, &[], &mut subject, &CancellationToken::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wires_rx.recv().await.unwrap()["model"], "configured-fixed");
    let original = store.semantic_wait(agent).unwrap().unwrap();
    handle.request_stop();
    broker_task.await.unwrap();
    drop((subject, store, handle));
    let until_expiry = (original.deadline_at - chrono::Utc::now())
        .to_std()
        .unwrap_or_default();
    tokio::time::sleep(until_expiry + Duration::from_millis(20)).await;

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let (runner, handle) =
        Broker::with_local_provider(LocalModelProvider::new(endpoint, "replacement".into()), 1)
            .unwrap();
    let broker_task = tokio::spawn(runner.run());
    let mut resumed = state(reopened.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    execute_step(2, &[], &mut resumed, &CancellationToken::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wires_rx.recv().await.unwrap()["model"], "replacement");
    let expired = reopened.semantic_wait(agent).unwrap().unwrap();
    assert!(matches!(expired.status, SemanticWaitStatus::Expired { .. }));
    assert_eq!(expired.wait_id, original.wait_id);
    assert_eq!(expired.started_at, original.started_at);
    assert_eq!(expired.deadline_at, original.deadline_at);
    assert_eq!(resumed.head.committed_step_no, 2);
    handle.request_stop();
    broker_task.await.unwrap();
    server.abort();
}

async fn serve_effort_original(
    listener: TcpListener,
    wire: tokio::sync::oneshot::Sender<serde_json::Value>,
    release: tokio::sync::oneshot::Receiver<()>,
) {
    let (mut socket, _) = listener.accept().await.unwrap();
    wire.send(read_wire(&mut socket).await).unwrap();
    release.await.unwrap();
    let body = serde_json::json!({
        "id":"effort-original", "type":"message", "role":"assistant", "model":"quota-alternate",
        "content":[{"type":"text", "text":OBSERVING}], "stop_reason":"end_turn",
        "usage":{"input_tokens":31, "output_tokens":17}
    })
    .to_string();
    socket.write_all(format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len(),
    ).as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
}

/// Actual AnthropicProvider serialization, Store/S0, hook stop, durable quota
/// admission and receipt recovery. A changed priced effort must refuse the
/// original seal before admission; a restored policy can send that same seal.
/// Its late terminal then survives a policy change and absent original runtime.
#[tokio::test]
async fn quota_anthropic_effort_matches_wire_and_preserves_original_resume() {
    use shenko_broker::effort::{AnthropicEffort, ProviderEffort};
    use shenko_kernel::hooks::HookPointId;
    let (dir, store, agent) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wire_tx, wire_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve_effort_original(listener, wire_tx, release_rx));
    let (runner, handle) = Broker::with_anthropic_provider(
        shenko_broker::provider::AnthropicProvider::with_endpoint(
            "quota-effort-fixture".into(),
            endpoint,
            "quota-alternate",
        ),
        1,
    )
    .unwrap();
    let broker_task = tokio::spawn(runner.run());
    let binding = handle.binding().clone();
    let mut policy = preseal_policy();
    policy.profiles.truncate(1);
    let costs = policy.profiles[0].cost_per_request.clone();
    policy.profiles[0].effort_levels = vec![shenko_quota::EffortLevel {
        effort: "high".into(),
        cost_per_request: costs,
    }];
    policy.profiles[0].max_output_tokens = std::num::NonZeroU32::new(61);
    store
        .record_quota_policy(&policy, chrono::Utc::now())
        .unwrap();
    // Reuse the real StopUnit fixture. The same handler/graph later clears;
    // no test-only production callback or replacement graph admits the seal.
    let (hooks, _registration, failing) =
        super::stop_registry(HookPointId::SUBJECT_BEFORE_INFERENCE);
    let hooks = Arc::new(hooks);
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone())
        .with_model_capabilities(Some(ProviderCapabilities {
            binding: binding.clone(),
            max_context_tokens: Some(32768),
            vision: None,
        }))
        .with_hooks(hooks.clone());
    subject.max_tokens = Some(73);
    let implicit_profile = subject.bind_context_profile().unwrap();
    let stopped = tokio::time::timeout(
        Duration::from_secs(5),
        execute_step(1, &[], &mut subject, &CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(stopped.to_string().contains("stopped the unit"));
    assert_eq!(subject.step.state, SubjectStepState::Preparing);
    let step_id = subject.step.step_id;
    let seal = subject.step.input_plan_ref.clone().unwrap();
    let sealed_bytes = store.cas.read_object(&seal.digest).unwrap();
    let input = super::super::frozen_input(&store, &subject.step).unwrap();
    let quota = input.provider_selection.quota.as_ref().unwrap();
    let effort = quota.effort.as_ref().unwrap();
    assert_eq!(input.schema_version, 20);
    assert!(!input.payload.tools.is_empty());
    assert_eq!(quota.max_output_tokens.unwrap().get(), 61);
    assert_eq!(effort.requested, "high");
    assert_eq!(
        effort.native,
        ProviderEffort::AnthropicMessages {
            level: AnthropicEffort::High
        }
    );
    assert_eq!(
        input.payload.native_options["output_config"]["effort"],
        "high"
    );
    assert_eq!(input.payload.max_tokens, Some(61));
    assert_eq!(input.context.reserved_output_tokens, 61);
    assert_ne!(
        input.context.profile_digest, implicit_profile,
        "explicit effort participates in context identity before preparation"
    );
    assert_eq!(input.provider_binding.as_ref(), Some(&binding));
    assert_eq!(store.quota_pacer().unwrap().reservations().count(), 0);

    failing.store(false, std::sync::atomic::Ordering::SeqCst);
    policy.revision += 1;
    policy.profiles[0].effort_levels[0].effort = "medium".into();
    store
        .record_quota_policy(&policy, chrono::Utc::now())
        .unwrap();
    let changed = tokio::time::timeout(
        Duration::from_secs(5),
        execute_step(1, &[], &mut subject, &CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap_err();
    let shenko_types::error::ShenkoError::Protocol(changed) = changed else {
        panic!("a new effort price cannot reinterpret the old native seal");
    };
    assert_eq!(changed.code, "QUOTA_EFFORT_BINDING_MISMATCH");
    assert_eq!(subject.step.state, SubjectStepState::Preparing);
    assert_eq!(subject.step.input_plan_ref.as_ref(), Some(&seal));
    assert_eq!(store.quota_pacer().unwrap().reservations().count(), 0);
    assert!(
        store
            .subject_request_attempts_for_step(agent, step_id)
            .unwrap()
            .is_empty()
    );

    policy.revision += 1;
    policy.profiles[0].effort_levels[0].effort = "high".into();
    policy.profiles[0].max_output_tokens = std::num::NonZeroU32::new(47);
    store
        .record_quota_policy(&policy, chrono::Utc::now())
        .unwrap();
    let changed = execute_step(1, &[], &mut subject, &CancellationToken::new())
        .await
        .unwrap_err();
    let shenko_types::error::ShenkoError::Protocol(changed) = changed else {
        panic!("a changed price cap must refuse the original seal");
    };
    assert_eq!(changed.code, "QUOTA_OUTPUT_BUDGET_BINDING_MISMATCH");
    assert_eq!(subject.step.input_plan_ref.as_ref(), Some(&seal));
    assert!(
        store
            .subject_request_attempts_for_step(agent, step_id)
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.quota_pacer().unwrap().reservations().count(), 0);

    policy.revision += 1;
    policy.profiles[0].max_output_tokens = std::num::NonZeroU32::new(61);
    store
        .record_quota_policy(&policy, chrono::Utc::now())
        .unwrap();
    subject.max_tokens = Some(901);
    let cancel = CancellationToken::new();
    let mut execution = Box::pin(execute_step(1, &[], &mut subject, &cancel));
    let wire = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            _response = wire_rx => _response.expect("the Messages wire delivered no body"),
            _ = &mut execution => panic!("the original high-effort seal ended before its Messages wire"),
        }
    }).await.expect("the exact original high-effort seal must reach Messages HTTP");
    assert_eq!(wire["model"], "quota-alternate");
    assert_eq!(wire["max_tokens"], 61);
    assert_eq!(
        wire["output_config"],
        input.payload.native_options["output_config"]
    );
    assert_eq!(wire["output_config"]["effort"], "high");
    cancel.cancel();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), &mut execution)
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    drop(execution);
    let attempt = store
        .subject_request_attempt(input.request_id)
        .unwrap()
        .unwrap();
    assert_eq!(attempt.input_plan_ref, seal);
    assert_eq!(attempt.state, SubjectRequestState::Dispatched);
    let send = attempt.send_id.unwrap();
    let admission = store
        .quota_pacer()
        .unwrap()
        .reservation(&send)
        .unwrap()
        .admission
        .clone();
    assert_eq!(
        handle.active_count(),
        1,
        "the cancelled waiter does not release the original send"
    );

    policy.revision += 1;
    policy.profiles[0].effort_levels[0].effort = "medium".into();
    policy.profiles[0].max_output_tokens = std::num::NonZeroU32::new(47);
    store
        .record_quota_policy(&policy, chrono::Utc::now())
        .unwrap();
    release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if store
                .subject_request_attempt(input.request_id)
                .unwrap()
                .unwrap()
                .state
                == SubjectRequestState::Terminal
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the original receipt owner retains the late terminal");
    let terminal = store
        .subject_request_attempt(input.request_id)
        .unwrap()
        .unwrap()
        .terminal
        .unwrap();
    let result: InferenceResult = serde_json::from_slice(
        &store
            .cas
            .read_object(&terminal.result_ref.as_ref().unwrap().digest)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        result.effective.native_options,
        input.payload.native_options
    );
    assert_eq!(result.effective.max_tokens, Some(61));
    handle.request_stop();
    tokio::time::timeout(Duration::from_secs(5), broker_task)
        .await
        .unwrap()
        .unwrap();
    drop((subject, handle, store));

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let (_offline, handle) = Broker::offline().unwrap();
    super::super::restore_inference_accounting(&reopened, agent, &handle).unwrap();
    let mut resumed = state(reopened.clone(), agent)
        .unwrap()
        .with_broker(handle.clone())
        .with_hooks(hooks);
    resumed.max_tokens = Some(999);
    assert!(
        tokio::time::timeout(
            Duration::from_secs(5),
            execute_step(1, &[], &mut resumed, &CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap()
        .is_some()
    );
    let committed = reopened
        .get_step(&resumed.head.branch_id, step_id)
        .unwrap()
        .unwrap();
    assert_eq!(committed.input_plan_ref.as_ref(), Some(&seal));
    assert_eq!(committed.active_request_id, Some(input.request_id));
    assert_eq!(
        reopened.cas.read_object(&seal.digest).unwrap(),
        sealed_bytes
    );
    assert_eq!(
        reopened
            .subject_request_attempts_for_step(agent, step_id)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        reopened
            .quota_pacer()
            .unwrap()
            .reservation(&send)
            .unwrap()
            .admission,
        admission
    );
    assert_eq!(handle.active_count(), 0);
    assert_eq!(resumed.head.committed_step_no, 1);
    assert_eq!(resumed.step.step_no, 2);
}

#[tokio::test]
async fn quota_known_effort_on_unmapped_runtime_refuses_before_s0() {
    use shenko_broker::{
        admission::CapacityProvenance,
        native_provider::NativeBackendProvider,
        profile::native_backends,
        resource::{ResourceDomain, ResourceDomainIdentity},
    };
    let (_dir, store, agent) = fixture();
    let runtime = NativeBackendProvider::new(
        native_backends::strata("http://127.0.0.1:1", "quota-alternate", "effort-unmapped"),
        None,
    )
    .unwrap();
    let domain = ResourceDomain::new(
        ResourceDomainIdentity {
            domain_id: "effort-unmapped".into(),
            engine_identity: "effort-unmapped".into(),
            engine_incarnation: None,
            epoch: 1,
        },
        1,
        CapacityProvenance::Unknown,
        None,
        CapacityProvenance::Unknown,
    );
    let (_runner, handle) = Broker::with_runtime(Arc::new(runtime), domain).unwrap();
    let mut policy = preseal_policy();
    policy.profiles.truncate(1);
    policy.profiles[0].effort_levels = vec![shenko_quota::EffortLevel {
        effort: "high".into(),
        cost_per_request: policy.profiles[0].cost_per_request.clone(),
    }];
    store
        .record_quota_policy(&policy, chrono::Utc::now())
        .unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone());
    let error = execute_step(1, &[], &mut subject, &CancellationToken::new())
        .await
        .unwrap_err();
    let shenko_types::error::ShenkoError::Protocol(error) = error else {
        panic!("a known name on an unmapped runtime must fail as unsupported");
    };
    assert_eq!(error.code, "QUOTA_EFFORT_BINDING_UNSUPPORTED");
    assert_eq!(subject.step.state, SubjectStepState::Planned);
    assert!(subject.step.input_plan_ref.is_none());
    assert!(
        store
            .subject_request_attempts_for_step(agent, subject.step.step_id)
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.quota_pacer().unwrap().reservations().count(), 0);
    assert!(
        store
            .quota_attempts("wire-fixture", "preseal-quota")
            .unwrap()
            .is_empty()
    );
    assert_eq!(handle.active_count(), 0);
}

#[tokio::test]
async fn provider_input_rejections_fail_closed_without_input_reselection() {
    for status in [
        "400 Bad Request",
        "413 Payload Too Large",
        "415 Unsupported Media Type",
        "422 Unprocessable Entity",
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (wires_tx, _wires_rx) = tokio::sync::mpsc::unbounded_channel();
        let body = r#"{"error":{"message":"fixture rejected the sealed input"}}"#.to_owned();
        let server = tokio::spawn(serve(listener, "rejection-fixture", vec![(status, body)], wires_tx));
        let (broker, handle) = Broker::with_local_provider(
            LocalModelProvider::new(endpoint, "rejection-fixture".into()),
            1,
        )
        .unwrap();
        let broker_task = tokio::spawn(broker.run());
        let (_dir, store, agent) = fixture();
        let mut subject = state(store.clone(), agent).unwrap().with_broker(handle);
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            execute_step(1, &[], &mut subject, &CancellationToken::new()),
        )
        .await
        .unwrap()
        .expect_err("provider refusal must not become a successful empty step");
        match &error {
            shenko_types::error::ShenkoError::Protocol(protocol) => {
                assert_eq!(protocol.code, "PROVIDER_REJECTED", "{status}");
                assert_eq!(
                    protocol.details["http_status"].as_u64(),
                    status.split(' ').next().unwrap().parse().ok()
                );
            }
            other => panic!("expected PROVIDER_REJECTED for {status}, got {other:?}"),
        }
        assert_eq!(store.load_subject(agent).unwrap().0.committed_step_no, 0);
        assert!(
            store
                .get_step(&subject.head.branch_id, subject.step.step_id)
                .unwrap()
                .is_some()
        );
        server.abort();
        broker_task.abort();
    }
}

/// The refusal receipt must not answer every later start once the credential
/// or the route works again.
#[tokio::test]
async fn a_repaired_credential_or_route_answers_the_refused_step_after_reopen() -> anyhow::Result<()> {
    for refusal in ["401 Unauthorized", "404 Not Found"] {
        let (dir, store, agent) = fixture();
        let event = message("hello");
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let (tx, mut wires) = tokio::sync::mpsc::unbounded_channel();
        let disposition = [("dispose", serde_json::json!({"event_id":event.event_id, "disposition":"acknowledged"}))];
        let server = tokio::spawn(serve(listener, "repaired", vec![
            (refusal, r#"{"error":{"message":"refused"}}"#.into()),
            ("200 OK", chat_body("done\n[end]", &disposition)),
        ], tx));
        let (broker, handle) = Broker::with_local_provider(LocalModelProvider::new(endpoint, "repaired".into()), 1)?;
        let worker = tokio::spawn(broker.run());
        let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
        admit_web_event(&store, agent, "first", &event);
        let cancel = CancellationToken::new();
        execute_step(1, std::slice::from_ref(&event), &mut subject, &cancel).await.unwrap_err();
        let first = wires.recv().await.unwrap();
        let refused = subject.step.step_id;
        drop((subject, store));

        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
        let mut subject = state(store.clone(), agent)?.with_broker(handle);
        let commit = tokio::time::timeout(Duration::from_secs(10),
            execute_step(1, &[], &mut subject, &cancel)).await??;
        assert!(commit.is_some(), "{refusal}: the step was not answered");
        assert_eq!(wires.try_recv()?, first, "{refusal}: the same sealed input is sent again");
        assert_eq!(store.load_subject(agent)?.0.committed_step_no, 1);
        assert_eq!(store.subject_request_attempts_for_step(agent, refused)?.len(), 2);
        server.abort();
        worker.abort();
    }
    Ok(())
}

#[tokio::test]
async fn rejected_correction_reopens_with_smaller_input_and_commits_once() -> anyhow::Result<()> {
    run_rejected_correction(false).await
}

#[tokio::test]
async fn rejected_correction_cannot_replan_twice_after_reopen() -> anyhow::Result<()> {
    run_rejected_correction(true).await
}

async fn run_rejected_correction(reject_again: bool) -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let event = message("first input");
    let fresh = message("intervene after refusal");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (tx, mut wires) = tokio::sync::mpsc::unbounded_channel();
    let mut script = vec![
        ("200 OK", chat_body("[end]\ninvalid continuation", &[])),
        ("400 Bad Request", r#"{"error":{"message":"input at least 262145 tokens exceeds 262144"}}"#.into()),
    ];
    if reject_again {
        script.extend_from_within(..);
    } else {
        let dispositions = [event.event_id, fresh.event_id].map(|id| (
            "dispose", serde_json::json!({"event_id":id, "disposition":"acknowledged"}),
        ));
        script.push(("200 OK", chat_body("done\n[end]", &dispositions)));
    }
    let server = tokio::spawn(serve(listener, "correction", script, tx));
    let (broker, handle) = Broker::with_local_provider(LocalModelProvider::new(endpoint, "correction".into()), 1)?;
    let worker = tokio::spawn(broker.run());
    let make_subject = |store| -> anyhow::Result<_> {
        let subject = state(store, agent)?.with_broker(handle.clone()).with_output_end_required(true)
            .with_model_capabilities(Some(ProviderCapabilities {
                binding: handle.binding().clone(), max_context_tokens: Some(220_000), vision: None,
            })).with_max_tokens(None);
        subject.context_registry.install(super::OfferedCapacityPolicy::new().0).unwrap();
        Ok(subject)
    };
    let mut subject = make_subject(store.clone())?;
    store.append_subject_raw_fact(&subject.head, EntityId::new(), "assistant",
        &serde_json::json!({"v":1,"text":"旧".repeat(100_000)}))?;
    admit_web_event(&store, agent, "first", &event);
    let cancel = CancellationToken::new();
    let original = subject.step.step_id;
    assert!(execute_step(1, std::slice::from_ref(&event), &mut subject, &cancel).await?.is_none());
    let parent = store.get_step(&subject.head.branch_id, original)?.unwrap();
    let rejection: ControlOutputRejection = serde_json::from_slice(&super::super::read_sealed(
        &store, parent.retry_reason_ref.as_ref().unwrap())?)?;
    assert_eq!(rejection.error.code, "CONTROL_PROTOCOL_INVALID");
    let original_input = super::super::frozen_input(&store, &parent)?;
    assert_eq!(original_input.context.reserved_output_tokens, 8_192);
    let first = wires.recv().await.unwrap();
    let err = execute_step(1, &[], &mut subject, &cancel).await.unwrap_err();
    assert!(matches!(err, shenko_types::error::ShenkoError::Protocol(ref p) if p.details["http_status"] == 400));
    let rejected = wires.recv().await.unwrap();
    let failed = subject.step.clone();
    assert_eq!(failed.state, SubjectStepState::RetryPending);
    let old = super::super::frozen_input(&store, &failed)?;
    assert!(old.context.correction_observation.is_some());
    assert_eq!(old.context.reserved_output_tokens, original_input.context.reserved_output_tokens);
    let original_estimate = original_input.context.estimated_input_tokens.unwrap();
    let correction_estimate = old.context.estimated_input_tokens.unwrap();
    assert!(correction_estimate > original_estimate);
    assert!(old.context.budget_input_tokens.unwrap() <= 148_265);
    assert!(rejected.to_string().len() > first.to_string().len());
    drop((subject, store));
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    admit_web_event(&store, agent, "fresh", &fresh);
    let subject = make_subject(store.clone())?;
    let mut task = tokio::spawn(super::super::run_subject_loop(subject, cancel.clone()));
    if reject_again {
        let error = tokio::time::timeout(Duration::from_secs(10), task).await??.unwrap_err();
        assert!(matches!(error, shenko_types::error::ShenkoError::Protocol(ref p) if p.details["http_status"] == 400));
        let revised = wires.try_recv()?;
        assert!(revised.to_string().len() < first.to_string().len());
        let second_correction = wires.try_recv()?;
        assert_ne!(second_correction, rejected);
        let (_, blocked) = store.load_subject(agent)?;
        assert_eq!(blocked.state, SubjectStepState::RetryPending);
        assert_ne!(blocked.step_id, failed.step_id);
        drop(store);
        let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
        let again = make_subject(reopened.clone())?;
        assert!(tokio::time::timeout(Duration::from_secs(5), super::super::run_subject_loop(again, cancel)).await?.is_err());
        assert_eq!(reopened.load_subject(agent)?.1.step_id, blocked.step_id);
        assert_eq!(reopened.subject_request_attempts_for_step(agent, blocked.step_id)?.len(), 1);
        assert!(wires.try_recv().is_err());
        server.abort();
        worker.abort();
        return Ok(());
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if store.load_subject(agent)?.0.committed_step_no >= 1 { break; }
            tokio::select! {
                _result = &mut task => anyhow::bail!("stopped before S1: {_result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {},
            }
        }
        anyhow::Ok(())
    }).await??;
    cancel.cancel();
    task.await??;
    let revised = wires.recv().await.unwrap().to_string();
    assert!(revised.contains("first input") && revised.contains("intervene after refusal"));
    // R0 already recorded this output and its rejection in history. A new
    // S0 must not append the failed correction a second time.
    assert_eq!(revised.matches("invalid continuation").count(), 1);
    assert!(revised.contains("CONTROL_PROTOCOL_INVALID"));
    assert!(revised.len() < rejected.to_string().len());
    let (head, next) = store.load_subject(agent)?;
    let committed = store.get_step(&head.branch_id, head.committed_step_id.unwrap())?.unwrap();
    let new = super::super::frozen_input(&store, &committed)?;
    assert!(new.context.correction_observation.is_none());
    let revised_budget = new.context.budget_input_tokens.unwrap();
    assert!(revised_budget < original_estimate);
    assert_ne!(new.request_id, old.request_id);
    assert_eq!(store.rejected_input_limit(&next)?, None);
    eprintln!("synthetic original={original_estimate} correction={correction_estimate} replanned={revised_budget}");
    let retired = store.get_step(&failed.branch_id, failed.step_id)?.unwrap();
    assert_eq!(retired.state, SubjectStepState::Retired);
    assert_eq!(retired.input_plan_ref, failed.input_plan_ref);
    assert_eq!(store.subject_request_attempts_for_step(agent, failed.step_id)?.len(), 1);
    assert_eq!(store.event_disposition_commit(agent, event.event_id)?, Some(head.committed_at));
    assert_eq!(store.event_disposition_commit(agent, fresh.event_id)?, Some(head.committed_at));
    assert!(store.committed_intents(None, None, 10)?.is_empty());
    server.abort();
    worker.abort();
    Ok(())
}

/// The refused first input of a step used to wait for another provider.
#[tokio::test]
async fn a_refused_first_input_is_selected_again_without_a_provider_change() -> anyhow::Result<()> {
    for refusal in ["400 Bad Request", "413 Payload Too Large", "415 Unsupported Media Type", "422 Unprocessable Entity"] {
        let (_dir, store, agent) = fixture();
        let (first, second) = (message("first input"), message("second input"));
        let refused = || (refusal, r#"{"error":{"message":"refused"}}"#.to_owned());
        let dispositions = [first.event_id, second.event_id].map(|id|
            ("dispose", serde_json::json!({"event_id": id, "disposition": "acknowledged"})));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let provider = LocalModelProvider::new(format!("http://{}", listener.local_addr()?), "refusing-fixture".into());
        let (wires_tx, mut wires) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(serve(listener, "refusing-fixture",
            vec![refused(), refused(), ("200 OK", chat_body("done\n[end]", &dispositions))], wires_tx));
        let (broker, handle) = Broker::with_local_provider(provider, 1)?;
        let worker = tokio::spawn(broker.run());
        let cancel = CancellationToken::new();
        let run = || -> anyhow::Result<_> {
            let subject = state(store.clone(), agent)?.with_broker(handle.clone()).with_output_end_required(true)
                .with_model_capabilities(Some(ProviderCapabilities {
                    binding: handle.binding().clone(), max_context_tokens: Some(262_000), vision: None,
                }));
            Ok(tokio::spawn(super::super::run_subject_loop(subject, cancel.clone())))
        };
        admit_web_event(&store, agent, "first", &first);
        let original = store.load_subject(agent)?.1.step_id;
        // The input cannot get smaller, so the new selection is still sent
        // once. Later runs send nothing until new input arrives.
        for expected in ["PROVIDER_REJECTED", "no further automatic", "no further automatic"] {
            let error = tokio::time::timeout(Duration::from_secs(15), run()?).await??.unwrap_err();
            assert!(error.to_string().contains(expected), "{refusal}: {error}");
        }
        let step = store.load_subject(agent)?.1;
        assert_ne!(step.step_id, original);
        assert!(wires.recv().await.is_some() && wires.recv().await.is_some() && wires.try_recv().is_err());

        admit_web_event(&store, agent, "second", &second);
        let task = run()?;
        tokio::time::timeout(Duration::from_secs(15), async {
            while store.load_subject(agent).unwrap().0.committed_step_no == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await?;
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await??;
        let wire = wires.recv().await.unwrap().to_string();
        assert!(wire.contains("first input") && wire.contains("second input"));
        server.abort();
        worker.abort();
    }
    Ok(())
}

/// Frozen images cannot be sealed again for another provider, so the refused
/// input is selected again once its own provider is gone.
#[tokio::test]
async fn a_refused_image_input_is_selected_again_for_another_provider() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, 14, 14);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header()?.write_image_data(&vec![7; 14 * 14 * 4])?;
    }
    let mut event = message("look at this");
    event.payload["attachment_refs"] = serde_json::json!([store.seal_web_attachment(&png, "p.png", "image/png")?]);
    admit_web_event(&store, agent, "image", &event);
    let done = chat_body("done\n[end]", &[("dispose", serde_json::json!({"event_id": event.event_id, "disposition": "acknowledged"}))]);
    let cancel = CancellationToken::new();
    let mut original = None;
    for (model, reply) in [("first-fixture", ("400 Bad Request", "{}".to_owned())), ("second-fixture", ("200 OK", done))] {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let provider = LocalModelProvider::new(format!("http://{}", listener.local_addr()?), model.into());
        let (wires_tx, mut wires) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(serve(listener, model, vec![reply], wires_tx));
        let (broker, handle) = Broker::with_local_provider(provider, 1)?;
        let worker = tokio::spawn(broker.run());
        let subject = state(store.clone(), agent)?.with_broker(handle.clone()).with_output_end_required(true)
            .with_model_capabilities(Some(ProviderCapabilities {
                binding: handle.binding().clone(), max_context_tokens: Some(262_000),
                vision: Some(ProviderVisionCaps { max_image_context: 262_000, patch_px: 14, max_images_per_request: None, video_clip_frames: None }),
            }));
        let task = tokio::spawn(super::super::run_subject_loop(subject, cancel.clone()));
        if let Some(original) = original {
            let wire = tokio::time::timeout(Duration::from_secs(15), wires.recv()).await?.unwrap();
            assert!(wire.to_string().contains("image_url"));
            assert_ne!(store.load_subject(agent)?.1.step_id, original);
            cancel.cancel();
            let _ = tokio::time::timeout(Duration::from_secs(10), task).await??;
        } else {
            tokio::time::timeout(Duration::from_secs(15), task).await??.unwrap_err();
            original = Some(store.load_subject(agent)?.1.step_id);
        }
        server.abort();
        worker.abort();
    }
    Ok(())
}

#[tokio::test]
async fn http_400_rejection_records_reconcilable_dispatch_lost_and_reseals_under_image_cap() {
    fn tiny_png(seed: u8) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 14, 14);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&vec![seed; 14 * 14 * 4]).unwrap();
        }
        bytes
    }

    async fn read_json_body(stream: &mut TcpStream) -> serde_json::Value {
        let mut buf = Vec::new();
        let (body_start, content_len) = loop {
            let mut chunk = [0_u8; 8192];
            let n = stream.read(&mut chunk).await.unwrap();
            assert_ne!(n, 0, "unexpected EOF reading HTTP request");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = std::str::from_utf8(&buf[..pos]).unwrap();
                let len: usize = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap();
                if buf.len() >= pos + 4 + len {
                    break (pos + 4, len);
                }
            }
        };
        serde_json::from_slice(&buf[body_start..body_start + content_len]).unwrap()
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    let server = tokio::spawn(async move {
        // Attempt 1: reject >5 images with HTTP 400.
        let (mut s1, _) = listener.accept().await.unwrap();
        let body1 = read_json_body(&mut s1).await;
        wires_tx.send(body1).unwrap();
        let err_body =
            r#"{"error":{"message":"At most 5 image(s) may be provided in one request."}}"#;
        s1.write_all(
            format!(
                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{err_body}",
                err_body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();

        // Attempt 2: accept capped request and return terminal answer.
        let (mut s2, _) = listener.accept().await.unwrap();
        let body2 = read_json_body(&mut s2).await;
        wires_tx.send(body2).unwrap();
        let ok_body = r#"{"id":"chatcmpl-400-ok","choices":[{"index":0,"message":{"role":"assistant","content":"已按上限处理最新5张图片"},"finish_reason":"stop"}],"usage":{"prompt_tokens":120,"completion_tokens":12,"total_tokens":132}}"#;
        s2.write_all(
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{ok_body}",
                ok_body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    });

    let (dir, store, agent) = fixture();
    let mut events = Vec::new();
    for idx in 0_u8..7 {
        let attachment = store
            .seal_web_attachment(&tiny_png(20 + idx), &format!("p{idx}.png"), "image/png")
            .unwrap();
        let mut event = super::message(&format!("上传第 {idx} 张图"));
        event.payload["attachment_refs"] = serde_json::json!([attachment]);
        super::admit_web_event(&store, agent, &format!("http400-img-{idx}"), &event);
        events.push(event);
    }

    let provider = LocalModelProvider::new(endpoint.clone(), "vision-400-fixture".into());
    let binding = provider.binding();
    let unbounded_caps = ProviderCapabilities {
        binding: binding.clone(),
        max_context_tokens: Some(262_144),
        vision: Some(ProviderVisionCaps {
            max_image_context: 262_144,
            patch_px: 14,
            max_images_per_request: None,
            video_clip_frames: None,
        }),
    };
    let (broker1, handle1) = Broker::with_local_provider(provider.clone(), 1).unwrap();
    let broker1_task = tokio::spawn(broker1.run());
    let mut subject1 = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle1)
        .with_model_capabilities(Some(unbounded_caps));
    let err = tokio::time::timeout(
        Duration::from_secs(15),
        execute_step(1, &events, &mut subject1, &CancellationToken::new()),
    )
    .await
    .expect("HTTP 400 attempt returns promptly")
    .expect_err("HTTP 400 must fail the attempt with PROVIDER_REJECTED");
    match &err {
        shenko_types::error::ShenkoError::Protocol(p) => {
            assert_eq!(p.code, "PROVIDER_REJECTED");
            assert_eq!(p.details["http_status"], 400);
        }
        other => panic!("expected PROVIDER_REJECTED protocol error, got {other:?}"),
    }
    broker1_task.abort();

    let (_, step_after_400) = store.load_subject(agent).unwrap();
    assert_eq!(step_after_400.state, SubjectStepState::RetryPending);
    let old_plan_ref = step_after_400.input_plan_ref.clone().unwrap();
    let old_plan_bytes = store.cas.read_object(&old_plan_ref.digest).unwrap();
    let orig_request_id = step_after_400.active_request_id.unwrap();
    let evidence: SubjectRetryEvidence = serde_json::from_slice(
        &store
            .cas
            .read_object(&step_after_400.retry_reason_ref.as_ref().unwrap().digest)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(evidence.request_id, orig_request_id);
    assert!(matches!(
        evidence.fact,
        InferenceRetryFact::DispatchLost { .. }
    ));

    // Wire 1 carried all 7 images before cap was applied.
    let wire1 = wires_rx.recv().await.expect("attempt 1 wire payload");
    let wire1_images = wire1["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter(|part| part["type"] == "image_url")
        .count();
    assert_eq!(wire1_images, 7);
    drop((subject1, store));

    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let capped_caps = ProviderCapabilities {
        binding: binding.clone(),
        max_context_tokens: Some(131_072),
        vision: Some(ProviderVisionCaps {
            max_image_context: 131_072,
            patch_px: 14,
            max_images_per_request: Some(5),
            video_clip_frames: None,
        }),
    };
    let (broker2, handle2) = Broker::with_local_provider(provider, 1).unwrap();
    let broker2_task = tokio::spawn(broker2.run());
    let subject2 = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle2)
        .with_model_capabilities(Some(capped_caps));
    let cancel = CancellationToken::new();
    let loop_task = tokio::spawn(super::super::run_subject_loop(subject2, cancel.clone()));
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let (head, _) = store.load_subject(agent).unwrap();
            if head.committed_step_no >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("reconciled HTTP 400 step must re-seal under image cap and commit");
    cancel.cancel();
    let stopped = tokio::time::timeout(Duration::from_secs(10), loop_task)
        .await
        .expect("loop settles after cancel");
    assert!(
        matches!(&stopped, Ok(Ok(()))),
        "unexpected stop: {stopped:?}"
    );
    server.abort();
    broker2_task.abort();

    let wire2 = wires_rx.recv().await.expect("attempt 2 wire payload");
    let wire2_images = wire2["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter(|part| part["type"] == "image_url")
        .count();
    assert_eq!(
        wire2_images, 5,
        "re-sealed wire request must cap images to newest 5"
    );
    assert!(
        wire2
            .to_string()
            .contains("当前模型一次最多看 5 张图"),
        "re-sealed wire request must include Chinese omission notice"
    );

    let attempts = store
        .subject_request_attempts_for_step(agent, step_after_400.step_id)
        .unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].input_plan_ref, old_plan_ref);
    assert_eq!(
        store.cas.read_object(&old_plan_ref.digest).unwrap(),
        old_plan_bytes
    );
    assert_ne!(attempts[1].input_plan_ref, old_plan_ref);

    let (head, _) = store.load_subject(agent).unwrap();
    let committed = store
        .get_step(&head.branch_id, step_after_400.step_id)
        .unwrap()
        .unwrap();
    assert_eq!(committed.state, SubjectStepState::Committed);
    let resealed = super::super::frozen_input(&store, &committed).unwrap();
    assert_eq!(
        resealed
            .context
            .capabilities
            .as_ref()
            .and_then(|c| c.max_context_tokens),
        Some(131_072)
    );
    assert_eq!(
        resealed
            .context
            .capabilities
            .as_ref()
            .and_then(|c| c.vision)
            .and_then(|v| v.max_images_per_request),
        Some(5)
    );
    assert!(
        resealed
            .context
            .payload_layout
            .as_ref()
            .unwrap()
            .vision_tokens
            > 0
    );
}

#[tokio::test]
async fn frozen_image_rebind_rejects_serializer_revision_and_prepared_generation_changes() {
    use shenko_broker::profile::native_backends;
    use shenko_types::generation::{PreparedRole, SealedGenerationBinding};
    use shenko_types::object::{ArtifactRef, Digest, SchemaRef, VersionedRef};

    fn tiny_png() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 14, 14);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&vec![42_u8; 14 * 14 * 4]).unwrap();
        }
        bytes
    }

    fn prepared_generation(tag: &[u8]) -> SealedGenerationBinding {
        let digest = Digest::blake3(tag);
        SealedGenerationBinding::compiled(
            PreparedRole::Provider,
            VersionedRef {
                artifact: ArtifactRef {
                    digest: digest.clone(),
                    locator: "native:fixture".into(),
                },
                symbol: "fixture.provider".into(),
                schema: SchemaRef {
                    name: "fixture/provider".into(),
                    major: 1,
                    digest,
                },
            },
            Digest::blake3(b"descriptor"),
            Digest::blake3(b"closure"),
        )
    }

    let (dir, store, agent) = fixture();
    let attachment = store
        .seal_web_attachment(&tiny_png(), "isolated.png", "image/png")
        .unwrap();
    let mut event = super::message("看下这张原图");
    event.payload["attachment_refs"] = serde_json::json!([attachment]);
    super::admit_web_event(&store, agent, "rebind-isolation-img", &event);

    let local_provider = LocalModelProvider::new(
        "http://127.0.0.1:18080".into(),
        "vision-isolation-fixture".into(),
    );
    let local_binding = local_provider.binding();
    let vision_caps = |binding: ProviderBinding| ProviderCapabilities {
        binding,
        max_context_tokens: Some(131_072),
        vision: Some(ProviderVisionCaps {
            max_image_context: 131_072,
            patch_px: 14,
            max_images_per_request: Some(5),
            video_clip_frames: None,
        }),
    };
    let (_broker, handle) = Broker::with_local_provider(local_provider, 1).unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(vision_caps(local_binding.clone())));
    let cancel = CancellationToken::new();
    cancel.cancel();
    execute_step(1, &[event], &mut subject, &cancel)
        .await
        .unwrap();
    let load_base_input = || super::super::frozen_input(&store, &subject.step).unwrap();
    assert!(
        load_base_input()
            .payload
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .any(|p| p.is_visual()),
        "sealed step input must contain the frozen image"
    );

    // 1. Local: timeout-only change on the same serializer_revision succeeds;
    //    changing serializer_revision on the same URL/model must refuse image reuse.
    let mut local_same_rev = load_base_input();
    let mut upgraded_timeout = local_binding.clone();
    if let ProviderBinding::Local {
        ref mut request_timeout_ms,
        ..
    } = upgraded_timeout
    {
        *request_timeout_ms = Some(600_000);
    }
    super::super::rebind_reconciled_input(
        &mut local_same_rev,
        &upgraded_timeout,
        None,
        None,
        None,
    )
    .expect("timeout-only Local upgrade with same serializer_revision may keep frozen image");

    let mut local_diff_rev_input = load_base_input();
    let mut local_diff_rev = local_binding.clone();
    if let ProviderBinding::Local {
        ref mut serializer_revision,
        ..
    } = local_diff_rev
    {
        *serializer_revision += 1;
    }
    let err = super::super::rebind_reconciled_input(
        &mut local_diff_rev_input,
        &local_diff_rev,
        None,
        Some(&vision_caps(local_diff_rev.clone())),
        None,
    )
    .expect_err("Local serializer_revision change must reject frozen image rebind");
    assert!(
        err.to_string().contains("frozen images cannot be rebound"),
        "unexpected error: {err}"
    );

    // 2. Anthropic: changing serializer_revision on the same endpoint/model/account
    //    must refuse image reuse, while default_max_tokens-only update succeeds.
    let anthropic_old = ProviderBinding::Anthropic {
        base_url: "https://api.anthropic.com".into(),
        model: "claude-opus-5-5".into(),
        api_version: "2026-10-21".into(),
        credential_fingerprint: Some(Digest::blake3(b"account-a").0),
        serializer_revision: 3,
        default_max_tokens: 8192,
    };
    let make_anthropic_input = || {
        let mut input = load_base_input();
        input.provider_binding = Some(anthropic_old.clone());
        input.context.capabilities = Some(Arc::new(vision_caps(anthropic_old.clone())));
        input
    };

    let mut anthropic_same_rev_input = make_anthropic_input();
    let mut anthropic_same_rev = anthropic_old.clone();
    if let ProviderBinding::Anthropic {
        ref mut default_max_tokens,
        ..
    } = anthropic_same_rev
    {
        *default_max_tokens = 16_384;
    }
    super::super::rebind_reconciled_input(
        &mut anthropic_same_rev_input,
        &anthropic_same_rev,
        None,
        None,
        None,
    )
    .expect("default_max_tokens-only Anthropic change with same serializer_revision succeeds");

    let mut anthropic_input = make_anthropic_input();
    let mut anthropic_diff_rev = anthropic_old;
    if let ProviderBinding::Anthropic {
        ref mut serializer_revision,
        ..
    } = anthropic_diff_rev
    {
        *serializer_revision = 4;
    }
    let err = super::super::rebind_reconciled_input(
        &mut anthropic_input,
        &anthropic_diff_rev,
        None,
        Some(&vision_caps(anthropic_diff_rev.clone())),
        None,
    )
    .expect_err("Anthropic serializer_revision change must reject frozen image rebind");
    assert!(
        err.to_string().contains("frozen images cannot be rebound"),
        "unexpected error: {err}"
    );

    // 3. Profile: changing `prepared` generation or profile `serializer_revision`
    //    on identical endpoint/model/auth/process_generation must refuse image reuse.
    let profile = native_backends::vllm(
        "http://127.0.0.1:18080",
        "vision-isolation-fixture",
        "fixture-domain",
    );
    let profile_prepared_a = ProviderBinding::Profile {
        profile: profile.clone(),
        prepared: Some(prepared_generation(b"prepared-v1")),
    };
    let profile_prepared_b = ProviderBinding::Profile {
        profile: profile.clone(),
        prepared: Some(prepared_generation(b"prepared-v2")),
    };
    let profile_unprepared = ProviderBinding::Profile {
        profile: profile.clone(),
        prepared: None,
    };
    let mut profile_diff_serializer = profile;
    profile_diff_serializer.serializer_revision += 1;
    let profile_diff_rev_binding = ProviderBinding::Profile {
        profile: profile_diff_serializer,
        prepared: Some(prepared_generation(b"prepared-v1")),
    };

    let make_profile_input = || {
        let mut input = load_base_input();
        input.provider_binding = Some(profile_prepared_a.clone());
        input.context.capabilities = Some(Arc::new(vision_caps(profile_prepared_a.clone())));
        input
    };

    let mut same_profile_input = make_profile_input();
    super::super::rebind_reconciled_input(
        &mut same_profile_input,
        &profile_prepared_a,
        None,
        Some(&vision_caps(profile_prepared_a.clone())),
        None,
    )
    .expect("identical Profile and prepared generation may re-seal capabilities");

    for (label, candidate) in [
        ("different prepared generation", profile_prepared_b),
        ("prepared removed", profile_unprepared),
        ("profile serializer_revision changed", profile_diff_rev_binding),
    ] {
        let mut attempt_input = make_profile_input();
        let err = super::super::rebind_reconciled_input(
            &mut attempt_input,
            &candidate,
            None,
            Some(&vision_caps(candidate.clone())),
            None,
        )
        .expect_err(label);
        assert!(
            err.to_string().contains("frozen images cannot be rebound"),
            "{label}: unexpected error: {err}"
        );
    }

    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

fn seed_retired_context_reselection(
    dir: &std::path::Path,
    store: &Store,
    step: &SubjectStep,
    input_limit: u32,
    input_plan_ref: Option<shenko_types::object::ObjectRef>,
) {
    let evidence = serde_json::json!({
        "schema_version": 1,
        "reason": "provider rejected pinned correction",
        "step_id": EntityId::new(),
        "next_step_id": step.step_id,
        "input_plan_ref": input_plan_ref,
        "prior_retry_reason_ref": null,
        "requests": [],
        "input_limit": input_limit,
    });
    let retry_reason_ref = store
        .cas
        .seal_object(
            &serde_json::to_vec(&evidence).unwrap(),
            "application/json",
            "inference_recovery",
            "SubjectContextReselection",
            1,
        )
        .unwrap()
        .object;
    let mut retired = step.clone();
    retired.step_id = EntityId::new();
    retired.state = SubjectStepState::Retired;
    retired.record_revision = RecordRevision(retired.record_revision.0 + 1);
    retired.input_plan_ref = input_plan_ref;
    retired.retry_reason_ref = Some(retry_reason_ref);
    let conn = rusqlite::Connection::open(dir.join("store.db")).unwrap();
    conn.execute(
        "INSERT INTO subject_steps (step_id, branch_id, step_no, state, record_revision, data, updated_commit_seq)
         VALUES (?1, ?2, ?3, 'retired', ?4, ?5, 999)",
        rusqlite::params![
            retired.step_id.to_string(),
            retired.branch_id.0.to_string(),
            retired.step_no as i64,
            retired.record_revision.0 as i64,
            serde_json::to_string(&retired).unwrap(),
        ],
    )
    .unwrap();
}

#[tokio::test]
async fn rejected_correction_model_switch_lifts_input_limit_and_commits_once() -> anyhow::Result<()> {
    run_rejected_correction_model_switch(false).await
}

#[tokio::test]
async fn rejected_correction_model_switch_still_enforces_single_reselection_cap() -> anyhow::Result<()> {
    run_rejected_correction_model_switch(true).await
}

async fn run_rejected_correction_model_switch(reject_on_model_b: bool) -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let event = message("first input");
    // Fresh immutable input larger than model A's sealed rejected input_limit,
    // reproducing the production lockout where the old model's input_limit
    // leaves no room for the replanned step even with compaction installed.
    let fresh = message(&"新".repeat(5_000));

    // Model A (old 262k model) produces invalid control, then 400s the pinned correction.
    let listener_a = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint_a = format!("http://{}", listener_a.local_addr()?);
    let (tx_a, mut wires_a) = tokio::sync::mpsc::unbounded_channel();
    let script_a = vec![
        ("200 OK", chat_body("[end]\ninvalid continuation", &[])),
        (
            "400 Bad Request",
            r#"{"error":{"message":"input exceeds model A context"}}"#.into(),
        ),
    ];
    let server_a = tokio::spawn(serve(listener_a, "qwen4-35b-a3b-w8a16", script_a, tx_a));
    let (broker_a, handle_a) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint_a.clone(), "qwen4-35b-a3b-w8a16".into()),
        1,
    )?;
    let worker_a = tokio::spawn(broker_a.run());

    let make_subject_a = |store: Arc<Store>| -> anyhow::Result<SubjectLoopState> {
        let subject = state(store, agent)?
            .with_broker(handle_a.clone())
            .with_output_end_required(true)
            .with_model_capabilities(Some(ProviderCapabilities {
                binding: handle_a.binding().clone(),
                max_context_tokens: Some(262_000),
                vision: None,
            }))
            .with_max_tokens(None);
        subject
            .context_registry
            .install(super::OfferedCapacityPolicy::new().0)
            .unwrap();
        Ok(subject)
    };

    let mut subject = make_subject_a(store.clone())?;
    admit_web_event(&store, agent, "first", &event);
    let cancel = CancellationToken::new();
    assert!(
        execute_step(1, std::slice::from_ref(&event), &mut subject, &cancel)
            .await?
            .is_none()
    );
    let _first = wires_a.recv().await.unwrap();
    let err = execute_step(1, &[], &mut subject, &cancel).await.unwrap_err();
    assert!(
        matches!(err, shenko_types::error::ShenkoError::Protocol(ref p) if p.details["http_status"] == 400)
    );
    let _rejected = wires_a.recv().await.unwrap();
    assert_eq!(subject.step.state, SubjectStepState::RetryPending);
    let failed_step = subject.step.clone();
    drop((subject, store));

    // Reopen on Model A with the large fresh message: Model A atomically retires
    // the rejected step into SubjectContextReselection (writing old input_limit),
    // then refuses preparation of the replacement step because the immutable input
    // exceeds Model A's sealed input_limit.
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    admit_web_event(&store, agent, "fresh", &fresh);
    let subject_a = make_subject_a(store.clone())?;
    let err = tokio::time::timeout(
        Duration::from_secs(10),
        super::super::run_subject_loop(subject_a, cancel.clone()),
    )
    .await?
    .unwrap_err();
    assert!(
        err.to_string().contains("exhausts available context"),
        "expected Model A to be locked out by its own rejected input_limit, got: {err}"
    );
    let (_, replanned_step) = store.load_subject(agent)?;
    assert_eq!(replanned_step.state, SubjectStepState::Planned);
    assert_ne!(replanned_step.step_id, failed_step.step_id);
    let constraint = store
        .rejected_input_constraint(&replanned_step)?
        .expect("SubjectContextReselection must record RejectedInputConstraint");
    assert_eq!(constraint.input_plan_ref, failed_step.input_plan_ref);
    let old_input_limit = constraint.input_limit;

    // Switch to Model B (400k model, different model ID on local endpoint).
    let listener_b = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint_b = format!("http://{}", listener_b.local_addr()?);
    let (tx_b, mut wires_b) = tokio::sync::mpsc::unbounded_channel();
    let script_b = if reject_on_model_b {
        vec![
            ("200 OK", chat_body("[end]\ninvalid continuation", &[])),
            (
                "400 Bad Request",
                r#"{"error":{"message":"model B rejected correction"}}"#.into(),
            ),
        ]
    } else {
        let dispositions = [event.event_id, fresh.event_id].map(|id| {
            (
                "dispose",
                serde_json::json!({"event_id": id, "disposition": "acknowledged"}),
            )
        });
        vec![("200 OK", chat_body("done on model B\n[end]", &dispositions))]
    };
    let server_b = tokio::spawn(serve(listener_b, "qwen4-35b-a3b-cyber", script_b, tx_b));
    let (broker_b, handle_b) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint_b, "qwen4-35b-a3b-cyber".into()),
        1,
    )?;
    let worker_b = tokio::spawn(broker_b.run());

    // Endpoint-scoped check: Model A is still clamped; Model B is unlocked.
    assert_eq!(
        super::super::scoped_rejected_input_limit(&store, &replanned_step, Some(handle_a.binding()))?,
        Some(old_input_limit)
    );
    assert_eq!(
        super::super::scoped_rejected_input_limit(&store, &replanned_step, Some(handle_b.binding()))?,
        None
    );

    let make_subject_b = |store: Arc<Store>| -> anyhow::Result<SubjectLoopState> {
        let subject = state(store, agent)?
            .with_broker(handle_b.clone())
            .with_output_end_required(true)
            .with_model_capabilities(Some(ProviderCapabilities {
                binding: handle_b.binding().clone(),
                max_context_tokens: Some(400_000),
                vision: None,
            }))
            .with_max_tokens(None);
        subject
            .context_registry
            .install(super::OfferedCapacityPolicy::new().0)
            .unwrap();
        Ok(subject)
    };

    let subject_b = make_subject_b(store.clone())?;
    let mut task = tokio::spawn(super::super::run_subject_loop(subject_b, cancel.clone()));
    if reject_on_model_b {
        let error = tokio::time::timeout(Duration::from_secs(10), task)
            .await??
            .unwrap_err();
        assert!(
            matches!(error, shenko_types::error::ShenkoError::Protocol(ref p) if p.details["http_status"] == 400)
        );
        let first_b = wires_b.try_recv()?;
        assert!(first_b.to_string().contains("first input"));
        let correction_b = wires_b.try_recv()?;
        assert!(correction_b.to_string().contains("CONTROL_PROTOCOL_INVALID"));
        let (_, blocked) = store.load_subject(agent)?;
        assert_eq!(blocked.state, SubjectStepState::RetryPending);
        let sealed_b = super::super::frozen_input(&store, &blocked)?;
        assert!(
            sealed_b.context.estimated_input_tokens.unwrap() > old_input_limit,
            "Model B must have lifted Model A's old input_limit={old_input_limit}"
        );
        assert!(sealed_b.context.correction_observation.is_some());
        drop(store);

        // Reopen on Model B: the once-per-(branch, step) reselection cap must
        // still stop a second automatic reselection even after switching models.
        let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
        let again = make_subject_b(reopened.clone())?;
        let stop_err = tokio::time::timeout(
            Duration::from_secs(5),
            super::super::run_subject_loop(again, cancel),
        )
        .await?
        .unwrap_err();
        assert!(
            stop_err.to_string().contains("no further automatic reselection"),
            "unexpected reopen error on Model B: {stop_err}"
        );
        assert_eq!(reopened.load_subject(agent)?.1.step_id, blocked.step_id);
        assert_eq!(
            reopened
                .subject_request_attempts_for_step(agent, blocked.step_id)?
                .len(),
            1
        );
        assert!(wires_b.try_recv().is_err());
        server_a.abort();
        worker_a.abort();
        server_b.abort();
        worker_b.abort();
        return Ok(());
    }

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if store.load_subject(agent)?.0.committed_step_no >= 1 {
                break;
            }
            tokio::select! {
                _result = &mut task => anyhow::bail!("stopped before S1 on Model B: {_result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {},
            }
        }
        anyhow::Ok(())
    })
    .await??;
    cancel.cancel();
    task.await??;

    let wire_b = wires_b.recv().await.unwrap().to_string();
    assert!(wire_b.contains("first input") && wire_b.contains(&"新".repeat(64)));
    let (head, next) = store.load_subject(agent)?;
    assert_eq!(head.committed_step_no, 1);
    let committed = store
        .get_step(&head.branch_id, head.committed_step_id.unwrap())?
        .unwrap();
    let sealed_b = super::super::frozen_input(&store, &committed)?;
    let estimate_b = sealed_b.context.estimated_input_tokens.unwrap();
    assert!(
        estimate_b > old_input_limit,
        "Model B committed estimate ({estimate_b}) should exceed Model A's lifted input_limit ({old_input_limit})"
    );
    assert_eq!(store.rejected_input_limit(&next)?, None);
    assert_eq!(
        store.event_disposition_commit(agent, event.event_id)?,
        Some(head.committed_at)
    );
    assert_eq!(
        store.event_disposition_commit(agent, fresh.event_id)?,
        Some(head.committed_at)
    );

    server_a.abort();
    worker_a.abort();
    server_b.abort();
    worker_b.abort();
    Ok(())
}

#[test]
fn scoped_rejected_input_limit_fails_closed_when_binding_unresolvable() {
    let model_a = LocalModelProvider::new(
        "http://127.0.0.1:18080".into(),
        "qwen4-35b-a3b-w8a16".into(),
    )
    .binding();
    let model_b = LocalModelProvider::new(
        "http://127.0.0.1:18080".into(),
        "qwen4-35b-a3b-cyber".into(),
    )
    .binding();
    let model_a_timeout = LocalModelProvider::new(
        "http://127.0.0.1:18080".into(),
        "qwen4-35b-a3b-w8a16".into(),
    )
    .with_request_timeout_ms(600_000)
    .unwrap()
    .binding();
    let mut model_a_diff_rev = model_a.clone();
    if let ProviderBinding::Local {
        ref mut serializer_revision,
        ..
    } = model_a_diff_rev
    {
        *serializer_revision += 1;
    }

    // 1. Missing input_plan_ref in SubjectContextReselection -> fail closed.
    {
        let (dir, store, agent) = fixture();
        let (_, step) = store.load_subject(agent).unwrap();
        seed_retired_context_reselection(&dir, &store, &step, 89_441, None);
        assert_eq!(
            super::super::scoped_rejected_input_limit(&store, &step, Some(&model_b)).unwrap(),
            Some(89_441)
        );
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    // 2. input_plan_ref present, but plan has provider_binding: null -> fail closed.
    {
        let (dir, store, agent) = fixture();
        let (_, step) = store.load_subject(agent).unwrap();
        let plan_ref = store
            .cas
            .seal_object(
                br#"{"schema_version":18,"provider_binding":null}"#,
                "application/json",
                "input_plans",
                "subject_step_input",
                18,
            )
            .unwrap()
            .object;
        seed_retired_context_reselection(&dir, &store, &step, 89_441, Some(plan_ref));
        assert_eq!(
            super::super::scoped_rejected_input_limit(&store, &step, Some(&model_b)).unwrap(),
            Some(89_441)
        );
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    // 3. input_plan_ref points to corrupt / unreadable plan bytes -> fail closed.
    {
        let (dir, store, agent) = fixture();
        let (_, step) = store.load_subject(agent).unwrap();
        let corrupt_plan_ref = store
            .cas
            .seal_object(
                b"not-valid-json",
                "application/json",
                "input_plans",
                "subject_step_input",
                18,
            )
            .unwrap()
            .object;
        seed_retired_context_reselection(&dir, &store, &step, 89_441, Some(corrupt_plan_ref));
        assert_eq!(
            super::super::scoped_rejected_input_limit(&store, &step, Some(&model_b)).unwrap(),
            Some(89_441)
        );
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    // 4. Valid provider_binding on rejected plan: None binding & same physical
    //    endpoint keep limit; different model or serializer_revision lifts it.
    {
        let (dir, store, agent) = fixture();
        let (_, step) = store.load_subject(agent).unwrap();
        let plan_bytes = serde_json::to_vec(&serde_json::json!({
            "schema_version": 18,
            "provider_binding": model_a,
        }))
        .unwrap();
        let plan_ref = store
            .cas
            .seal_object(
                &plan_bytes,
                "application/json",
                "input_plans",
                "subject_step_input",
                18,
            )
            .unwrap()
            .object;
        seed_retired_context_reselection(&dir, &store, &step, 89_441, Some(plan_ref));
        assert_eq!(
            super::super::scoped_rejected_input_limit(&store, &step, None).unwrap(),
            Some(89_441)
        );
        assert_eq!(
            super::super::scoped_rejected_input_limit(&store, &step, Some(&model_a)).unwrap(),
            Some(89_441)
        );
        assert_eq!(
            super::super::scoped_rejected_input_limit(&store, &step, Some(&model_a_timeout)).unwrap(),
            Some(89_441)
        );
        assert_eq!(
            super::super::scoped_rejected_input_limit(&store, &step, Some(&model_b)).unwrap(),
            None
        );
        assert_eq!(
            super::super::scoped_rejected_input_limit(&store, &step, Some(&model_a_diff_rev)).unwrap(),
            None
        );
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    // 5. Cross-endpoint chain with an unreadable ancestor on the rejecting
    //    endpoint must fail closed to constraint.input_limit.
    {
        let (dir, store, agent) = fixture();
        let (_, step) = store.load_subject(agent).unwrap();
        let corrupt_ancestor_ref = store
            .cas
            .seal_object(
                b"corrupt-ancestor-json",
                "application/json",
                "input_plans",
                "subject_step_input",
                18,
            )
            .unwrap()
            .object;
        let child_bytes = serde_json::to_vec(&serde_json::json!({
            "schema_version": 18,
            "provider_binding": model_b,
            "context": {
                "estimated_input_tokens": 120_000,
                "correction_observation": {
                    "parent_input_ref": corrupt_ancestor_ref,
                }
            }
        }))
        .unwrap();
        let child_ref = store
            .cas
            .seal_object(
                &child_bytes,
                "application/json",
                "input_plans",
                "subject_step_input",
                18,
            )
            .unwrap()
            .object;
        seed_retired_context_reselection(&dir, &store, &step, 49_999, Some(child_ref));
        assert_eq!(
            super::super::scoped_rejected_input_limit(&store, &step, Some(&model_b)).unwrap(),
            Some(49_999)
        );
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn reconciled_rebind_scopes_rejected_input_limit_to_physical_endpoint() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let (_broker_a, handle_a) = Broker::with_local_provider(
        LocalModelProvider::new(
            "http://127.0.0.1:18080".into(),
            "qwen4-35b-a3b-w8a16".into(),
        ),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?
        .with_broker(handle_a.clone())
        .with_output_end_required(true)
        .with_model_capabilities(Some(ProviderCapabilities {
            binding: handle_a.binding().clone(),
            max_context_tokens: Some(262_000),
            vision: None,
        }))
        .with_max_tokens(None);
    let attempt = arm(&mut subject).await;
    store.mark_subject_request_dispatched(attempt.request_id)?;
    assert!(
        execute_step(1, &[], &mut subject, &CancellationToken::new())
            .await?
            .is_none()
    );
    assert_eq!(subject.step.state, SubjectStepState::RetryPending);
    // Explicit operator reconciliation transitions DispatchLost -> OperatorReconciled,
    // so step_retry_is_reconciled(&store, &reconciled_step) is true.
    let reconciled_step = store.reconcile_subject_dispatch_debt(
        agent,
        "operator confirmed prior vLLM dispatch terminated",
    )?;
    assert_eq!(reconciled_step.state, SubjectStepState::RetryPending);
    let sealed_input = super::super::frozen_input(&store, &reconciled_step)?;
    let estimate = sealed_input.context.estimated_input_tokens.unwrap();
    let tight_limit = estimate.saturating_sub(10).max(1);
    assert!(estimate > tight_limit);

    // Seed a SubjectContextReselection from Model A whose input_limit is below
    // this reconciled step's complete estimate.
    seed_retired_context_reselection(
        &dir,
        &store,
        &reconciled_step,
        tight_limit,
        reconciled_step.input_plan_ref.clone(),
    );

    // 1. Same physical endpoint capability reseal (same binding, updated live
    //    max_context_tokens) must still enforce tight_limit.
    let mut same_caps_subject = state(store.clone(), agent)?
        .with_broker(handle_a.clone())
        .with_model_capabilities(Some(ProviderCapabilities {
            binding: handle_a.binding().clone(),
            max_context_tokens: Some(300_000),
            vision: None,
        }))
        .with_max_tokens(None);
    let err = execute_step(1, &[], &mut same_caps_subject, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("rebound input exceeds the persistent rejected-input limit"),
        "same-endpoint capability reseal should still be bounded: {err}"
    );

    // 2. Same physical endpoint via non-endpoint binding diff (timeout-only
    //    update, forcing the for_binding Err -> rebind branch) must still enforce
    //    tight_limit.
    let (_broker_a_timeout, handle_a_timeout) = Broker::with_local_provider(
        LocalModelProvider::new(
            "http://127.0.0.1:18080".into(),
            "qwen4-35b-a3b-w8a16".into(),
        )
        .with_request_timeout_ms(600_000)?,
        1,
    )?;
    let mut same_endpoint_rebind = state(store.clone(), agent)?
        .with_broker(handle_a_timeout.clone())
        .with_model_capabilities(Some(ProviderCapabilities {
            binding: handle_a_timeout.binding().clone(),
            max_context_tokens: Some(300_000),
            vision: None,
        }))
        .with_max_tokens(None);
    let err = execute_step(1, &[], &mut same_endpoint_rebind, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("rebound input exceeds the persistent rejected-input limit"),
        "same-endpoint timeout rebind should still be bounded: {err}"
    );

    // 3. Cross physical endpoint rebind to Model B must lift Model A's
    //    rejected input_limit, re-seal, dispatch, and commit S1.
    let listener_b = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint_b = format!("http://{}", listener_b.local_addr()?);
    let (tx_b, mut wires_b) = tokio::sync::mpsc::unbounded_channel();
    let server_b = tokio::spawn(serve(
        listener_b,
        "qwen4-35b-a3b-cyber",
        vec![("200 OK", chat_body("rebound on model B\n[end]", &[]))],
        tx_b,
    ));
    let (broker_b, handle_b) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint_b, "qwen4-35b-a3b-cyber".into()),
        1,
    )?;
    let worker_b = tokio::spawn(broker_b.run());

    let mut cross_endpoint_subject = state(store.clone(), agent)?
        .with_broker(handle_b.clone())
        .with_model_capabilities(Some(ProviderCapabilities {
            binding: handle_b.binding().clone(),
            max_context_tokens: Some(400_000),
            vision: None,
        }))
        .with_max_tokens(None);
    execute_step(1, &[], &mut cross_endpoint_subject, &CancellationToken::new()).await?;
    assert!(wires_b.try_recv().is_ok());
    let (head, _) = store.load_subject(agent)?;
    assert_eq!(head.committed_step_no, 1);

    server_b.abort();
    worker_b.abort();
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test]
async fn rejected_correction_cross_endpoint_chain_filters_limit_by_endpoint() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let event = message("first input");
    // Fresh input that exceeds Model A's smaller parent estimate (E_A - 1)
    // while staying strictly below Model B's own rejected correction estimate (E_B - 1).
    let fresh = message(&"新".repeat(2_000));

    // Model A succeeds with a large invalid control output so the pinned
    // correction estimate (E_B) is significantly larger than Model A's original
    // estimate (E_A).
    let listener_a = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint_a = format!("http://{}", listener_a.local_addr()?);
    let (tx_a, mut wires_a) = tokio::sync::mpsc::unbounded_channel();
    let long_invalid = format!("[end]\n{}", "错".repeat(5_000));
    let server_a = tokio::spawn(serve(
        listener_a,
        "qwen4-35b-a3b-w8a16",
        vec![("200 OK", chat_body(&long_invalid, &[]))],
        tx_a,
    ));
    let (broker_a, handle_a) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint_a, "qwen4-35b-a3b-w8a16".into()),
        1,
    )?;
    let worker_a = tokio::spawn(broker_a.run());

    let mut subject_a = state(store.clone(), agent)?
        .with_broker(handle_a.clone())
        .with_output_end_required(true)
        .with_model_capabilities(Some(ProviderCapabilities {
            binding: handle_a.binding().clone(),
            max_context_tokens: Some(262_000),
            vision: None,
        }))
        .with_max_tokens(None);
    subject_a
        .context_registry
        .install(super::OfferedCapacityPolicy::new().0)
        .unwrap();
    admit_web_event(&store, agent, "first", &event);

    let cancel = CancellationToken::new();
    let original_step_id = subject_a.step.step_id;
    assert!(
        execute_step(1, std::slice::from_ref(&event), &mut subject_a, &cancel)
            .await?
            .is_none()
    );
    let _wire_a = wires_a.recv().await.unwrap();
    let parent_step = store.get_step(&subject_a.head.branch_id, original_step_id)?.unwrap();
    let parent_input = super::super::frozen_input(&store, &parent_step)?;
    let estimate_a = parent_input.context.estimated_input_tokens.unwrap();

    // Seal & arm the pinned correction on Model A, then interrupt & reconcile
    // it so the next execution rebinds the pinned correction onto Model B
    // (creating a real A -> B correction chain).
    let attempt = arm(&mut subject_a).await;
    store.mark_subject_request_dispatched(attempt.request_id)?;
    assert!(
        execute_step(1, &[], &mut subject_a, &cancel)
            .await?
            .is_none()
    );
    assert_eq!(subject_a.step.state, SubjectStepState::RetryPending);
    let reconciled = store.reconcile_subject_dispatch_debt(
        agent,
        "operator confirmed model A correction terminated before switching to model B",
    )?;
    assert_eq!(reconciled.state, SubjectStepState::RetryPending);
    drop(subject_a);

    // Model B receives the rebound correction (estimate_b > estimate_a) and
    // rejects it with HTTP 400, then accepts the replanned step on Model B.
    let listener_b = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint_b = format!("http://{}", listener_b.local_addr()?);
    let (tx_b, mut wires_b) = tokio::sync::mpsc::unbounded_channel();
    let dispositions = [event.event_id, fresh.event_id].map(|id| {
        (
            "dispose",
            serde_json::json!({"event_id": id, "disposition": "acknowledged"}),
        )
    });
    let server_b = tokio::spawn(serve(
        listener_b,
        "qwen4-35b-a3b-cyber",
        vec![
            (
                "400 Bad Request",
                r#"{"error":{"message":"model B rejected rebound correction"}}"#.into(),
            ),
            ("200 OK", chat_body("committed on model B\n[end]", &dispositions)),
        ],
        tx_b,
    ));
    let (broker_b, handle_b) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint_b, "qwen4-35b-a3b-cyber".into()),
        1,
    )?;
    let worker_b = tokio::spawn(broker_b.run());

    let make_subject_b = |store: Arc<Store>| -> anyhow::Result<SubjectLoopState> {
        let subject = state(store, agent)?
            .with_broker(handle_b.clone())
            .with_output_end_required(true)
            .with_model_capabilities(Some(ProviderCapabilities {
                binding: handle_b.binding().clone(),
                max_context_tokens: Some(400_000),
                vision: None,
            }))
            .with_max_tokens(None);
        subject
            .context_registry
            .install(super::OfferedCapacityPolicy::new().0)
            .unwrap();
        Ok(subject)
    };

    let mut subject_b = make_subject_b(store.clone())?;
    let err = execute_step(1, &[], &mut subject_b, &cancel).await.unwrap_err();
    assert!(
        matches!(err, shenko_types::error::ShenkoError::Protocol(ref p) if p.details["http_status"] == 400)
    );
    let _rejected_b = wires_b.recv().await.unwrap();
    let rejected_step_b = subject_b.step.clone();
    let sealed_b_rejected = super::super::frozen_input(&store, &rejected_step_b)?;
    let estimate_b = sealed_b_rejected.context.estimated_input_tokens.unwrap();
    assert!(
        estimate_b > estimate_a + 3_000,
        "expected rebound correction on Model B ({estimate_b}) to exceed Model A parent ({estimate_a})"
    );
    drop((subject_b, store));

    // Reopen on Model B with the fresh input: Model B triggers
    // SubjectContextReselection (whose raw store input_limit is estimate_a - 1),
    // but scoped_rejected_input_limit filters the chain by endpoint B so B is
    // constrained by estimate_b - 1 (not A's estimate_a - 1) and commits S1.
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    admit_web_event(&store, agent, "fresh", &fresh);
    let subject_b = make_subject_b(store.clone())?;
    let mut task = tokio::spawn(super::super::run_subject_loop(subject_b, cancel.clone()));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if store.load_subject(agent)?.0.committed_step_no >= 1 {
                break;
            }
            tokio::select! {
                _result = &mut task => anyhow::bail!("Model B stopped before S1: {_result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {},
            }
        }
        anyhow::Ok(())
    })
    .await??;
    cancel.cancel();
    task.await??;

    let _wire_b_committed = wires_b.recv().await.unwrap();
    let (head, _) = store.load_subject(agent)?;
    assert_eq!(head.committed_step_no, 1);
    let committed = store
        .get_step(&head.branch_id, head.committed_step_id.unwrap())?
        .unwrap();
    // Raw store constraint still holds the cross-chain minimum (estimate_a - 1),
    // while endpoint-scoped lookup for Model B returns estimate_b - 1 and for
    // Model A (non-rejecting endpoint) returns None.
    assert_eq!(store.rejected_input_limit(&committed)?, Some(estimate_a - 1));
    assert_eq!(
        super::super::scoped_rejected_input_limit(&store, &committed, Some(handle_b.binding()))?,
        Some(estimate_b - 1)
    );
    assert_eq!(
        super::super::scoped_rejected_input_limit(&store, &committed, Some(handle_a.binding()))?,
        None
    );
    let committed_input = super::super::frozen_input(&store, &committed)?;
    let committed_estimate = committed_input.context.estimated_input_tokens.unwrap();
    assert!(
        committed_estimate >= estimate_a && committed_estimate < estimate_b,
        "Model B committed estimate ({committed_estimate}) must exceed Model A's limit ({}) while respecting Model B's limit ({})",
        estimate_a - 1,
        estimate_b - 1
    );

    server_a.abort();
    worker_a.abort();
    server_b.abort();
    worker_b.abort();
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test]
async fn restart_retry_surfaces_real_reason_and_retires_cleanly_without_false_uncommitted_alarm()
-> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let (_broker, handle) = broker();
    let mut subject = state(store.clone(), agent)?.with_broker(handle);
    let attempt = arm(&mut subject).await;
    let interrupted_step_id = subject.step.step_id;
    store.mark_subject_request_dispatched(attempt.request_id)?;
    store.journal_runtime_error(agent, shenko_store::RuntimeErrorContext {
        kind: "inference_broker".into(),
        message: "INFERENCE_OBSERVATION_STOPPED: local observation stopped during shutdown".into(),
        extra: serde_json::json!({"request_id":attempt.request_id}),
        ..Default::default()
    });
    receipt(&subject, &attempt, InferenceStatus::Failed, TerminationKind::Unknown);
    let input = super::super::frozen_input(&store, &subject.step)?;
    let mut step = subject.step.clone();
    super::super::recover_awaiting_model(&mut subject, &mut step, &input)?;
    super::super::retry_continuation(&mut subject, None, true, &CancellationToken::new())?;
    let reason = super::super::retry_reason_summary(&subject, None)
        .expect("retry_reason_summary should read DispatchLost reason");
    assert!(
        reason.contains("INFERENCE_OBSERVATION_STOPPED"),
        "expected real shutdown reason, got: {reason}"
    );

    // Cleanly retire step 1 into a fresh same-step-number Planned replacement (as restart recovery does).
    super::super::reselect_inference(
        &mut subject,
        shenko_store::subject_request::InferenceReselection::Interrupted(
            "the original inference outcome is unknown",
        ),
    )?;
    assert_eq!(subject.step.step_no, 1);
    assert_ne!(subject.step.step_id, interrupted_step_id);
    assert_eq!(subject.step.state, SubjectStepState::Planned);

    // Settling the retired step's retry streak must NOT emit a false red `subject_retry_uncommitted` alarm.
    let retry_streak = Some((chrono::Utc::now(), reason.clone(), 1));
    super::super::journal_retry_settlement(
        &subject,
        1,
        interrupted_step_id,
        &Ok(None),
        retry_streak,
    );
    let errors = store.recent_runtime_errors(agent, 20)?;
    assert!(
        errors
            .iter()
            .all(|error| error.kind.as_deref() != Some("subject_retry_uncommitted")),
        "clean same-step replacement must not emit subject_retry_uncommitted: {errors:?}"
    );

    // By contrast, a genuine error outcome on the active step still records `subject_retry_uncommitted`.
    let active_step_id = subject.step.step_id;
    super::super::journal_retry_settlement(
        &subject,
        1,
        active_step_id,
        &Err(shenko_types::error::ShenkoError::other("backend stalled")),
        Some((chrono::Utc::now(), "backend stalled".into(), 2)),
    );
    let errors_after = store.recent_runtime_errors(agent, 20)?;
    assert!(
        errors_after
            .iter()
            .any(|error| error.kind.as_deref() == Some("subject_retry_uncommitted")),
        "genuine uncommitted failure must still journal subject_retry_uncommitted: {errors_after:?}"
    );
    drop(subject);
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
