//! The common durable publication consumer for every configured channel.
use std::sync::Arc;

use anyhow::Result;

use crate::runtime_channels::journal_channel_error;

pub(crate) fn spawn(
    channel_registry: &shenko_types::channel::ChannelRegistry,
    store: &Arc<shenko_store::Store>,
    agent_id: shenko_types::ids::EntityId,
    consumer_cancel: &tokio_util::sync::CancellationToken,
    cancel: &tokio_util::sync::CancellationToken,
    gate: &crate::runtime_subject::ModelGate,
) {
    // Outbound publications across every registered channel: the
    // model emits an explicit target so we never guess who to
    // answer. T1 (arm_publication) claims the intent and arms the
    // durable operation before the network is touched; the
    // provider's answer is E1 evidence. A ready target with no
    // operation that no installed plugin serves is refused as
    // never dispatched — durable, effect none, and it never
    // cancels the runtime. A legacy ready row that already owns
    // an operation stays pending reconciliation instead.
    // X03.
    let reply_registry = channel_registry.clone();
    let reply_store = Arc::clone(store);
    let reply_agent = agent_id;
    let cancel_replies = consumer_cancel.clone();
    let reply_failure = cancel.clone();
    let health = gate.health.clone();
    let runtime = gate.runtime;
    tokio::spawn(async move {
        let result: Result<()> = async {
        let mut tick=tokio::time::interval(std::time::Duration::from_millis(250));
        loop {
            tokio::select! { biased;
                _ = cancel_replies.cancelled() => break,
                _ = tick.tick() => {}
            }
            if !health.is_eligible(runtime) {
                tick.reset_after(std::time::Duration::from_secs(5));
                continue;
            }
            // The ready index owns the work.
            let pass: Result<()> = async {
            for publication in reply_store.ready_publications(32)? {
                let intent_id = publication.intent_id;
                let target = &publication.target;
                let mut candidates = reply_registry.plugins().into_iter().filter(|handle| {
                    handle.channel_id() == target.channel && (target.account.is_empty() || handle.account_scope() == target.account)
                });
                let Some(plugin) = candidates.next().filter(|_| candidates.next().is_none()) else {
                    // Ordinary ready publications have no operation and are
                    // safe to refuse as never dispatched. A legacy armed row
                    // is excluded from the ready index; if a racing arm wins
                    // here, refusal fails and leaves it for reconciliation.
                    // Never dispatched: durable refusal, runtime keeps running.
                    if let Err(error) = reply_store.refuse_publication(
                        intent_id,
                        "no unique installed channel serves the target account",
                    ) {
                        tracing::warn!(err=%error, %intent_id, "publication refusal not committed");
                    }
                    continue;
                };
                if let Some(expected) = reply_store.publication_executor(intent_id)? {
                    let artifact = shenko_kernel::native_artifact::native_artifact_digest()?;
                    let observed = shenko_types::tool::ToolExecutor::channel(&plugin, &artifact);
                    if observed.as_ref() != Ok(&expected) {
                        reply_store.refuse_publication(intent_id, "S0 所选渠道、账号或实现已被替换")?;
                        continue;
                    }
                }
                let dispatch = match plugin.describe(target, &publication.content) {
                    Ok(dispatch) => dispatch,
                    Err(error @ shenko_types::channel::ChannelError::ValidationUnavailable { .. }) => {
                        // Still ready, with no operation. Revalidate on a later
                        // pass without refusing this intent or arming a send.
                        tracing::warn!(err=%error, %intent_id, "publication validation deferred");
                        tick.reset_after(std::time::Duration::from_secs(5));
                        continue;
                    }
                    Err(error) => {
                        if let Err(refusal_error) =
                            reply_store.refuse_publication(intent_id, &error.to_string())
                        {
                            tracing::warn!(err=%refusal_error, %intent_id, "publication refusal not committed");
                        }
                        continue;
                    }
                };
                // T1: claim + arm before the network. None means
                // another dispatcher owns it — never a second send.
                // Arming reaches Store admission: Node BEGIN IMMEDIATE busy
                // waits, the closure walk and voter replication over SSH.
                // Run it on the blocking pool so it never parks a runtime
                // worker that other tasks (and the socket readers) need.
                let armed = {
                    let store = Arc::clone(&reply_store);
                    let dispatch = dispatch.clone();
                    tokio::task::spawn_blocking(move || store.arm_publication(intent_id, &dispatch))
                        .await
                        .map_err(|error| anyhow::anyhow!("publication arming task failed: {error}"))??
                };
                let Some(armed) = armed else {
                    // Not an error and not a send: either another
                    // writer owns the intent, or T1 committed that this
                    // reply can never be dispatched (cancelled reply,
                    // epoch advance, blocked authority). The committed
                    // task outcome distinguishes them; a never-dispatched
                    // reply becomes a subject-readable fact instead of a
                    // silent no-op, and the consumer keeps running.
                    project_never_dispatched_publication(
                        &reply_store,
                        intent_id,
                        &publication.target.channel,
                        &publication.target.account,
                    );
                    continue;
                };
                let mut dispatch = dispatch;
                dispatch.echo = Some(armed.operation_id.to_string());
                let outcome = match plugin.dispatch(&dispatch, &publication.content).await {
                    Ok(receipt) => {
                        reply_store.record_publication_receipt(&armed, &receipt)?;
                        if receipt.accepted { "accepted" } else { "rejected" }
                    }
                    Err(
                        error @ (shenko_types::channel::ChannelError::Transport { .. }
                        | shenko_types::channel::ChannelError::Unknown { .. }),
                    ) => {
                        // The request may have been executed. The
                        // effect is unknown; reconciliation
                        // settles it and never blind-resends.
                        let detail = error.to_string();
                        let response = match error {
                            shenko_types::channel::ChannelError::Unknown { response, .. } => response,
                            _ => None,
                        };
                        reply_store.record_publication_unknown(&armed, &detail, response)?;
                        "unknown"
                    }
                    Err(error) => {
                        // Deterministic refusal after arming
                        // (unsupported/unresolved/rejected): the
                        // effect is none and the operation is
                        // resolved failed.
                        reply_store.record_publication_refusal(&armed, &error.to_string())?;
                        "refused"
                    }
                };
                reply_store.record_channel_fact(&shenko_store::channel::NewChannelFact {
                    channel: publication.target.channel.clone(),
                    account: armed.account.clone(),
                    kind: "publication_outcome".to_string(),
                    state: outcome.to_string(),
                    subject_ref: Some(intent_id.to_string()),
                    detail: serde_json::json!({
                        "operation_id": armed.operation_id.to_string(),
                        "kind": publication.target.kind,
                    }),
                })?;
            }
            Ok(())
            }.await;
            if let Err(error) = pass {
                if !error.downcast_ref::<shenko_types::error::ShenkoError>()
                    .is_some_and(shenko_types::authority::is_model_evidence_fenced) {
                    return Err(error);
                }
                tick.reset_after(std::time::Duration::from_secs(5));
            }
        }
        Ok(())
        }.await;
        if let Err(error) = result {
            journal_channel_error(
                &reply_store,
                reply_agent,
                "channel_publication_consumer_failed",
                "shenko::channel_publication_consumer",
                error.to_string(),
                serde_json::json!({}),
            );
            tracing::error!(err=%error, "publication consumer stopped; reopen writer and reconcile");
            reply_failure.cancel();
        }
    });

}

/// Project "this ready reply will never be dispatched" as a channel fact.
///
/// `Store::arm_publication` answers `Ok(None)` for two very different cases:
/// another writer already owns the intent, or T1 committed a terminal
/// `publication_never_dispatched` outcome because no attempt can exist
/// (cancelled reply, epoch advance, blocked authority). The second case is a
/// committed fact, not a transport failure: the subject may author a new reply
/// later. Reading the task's sealed outcome is the discriminator; every failure
/// here is only a missing projection, never a reason to stop the consumer or
/// retry the send.
fn project_never_dispatched_publication(
    store: &shenko_store::store::Store,
    intent_id: shenko_types::ids::EntityId,
    channel: &str,
    account: &str,
) {
    let task = match store.external_task(intent_id) {
        Ok(task) => task,
        Err(_) => return, // no task row: another writer owns it
    };
    let shenko_types::task::TaskState::Terminal { outcome_ref } = task.state else {
        return;
    };
    let bytes = match store.cas.read_object(&outcome_ref.digest) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(err=%error, %intent_id, "never-dispatched outcome unreadable");
            return;
        }
    };
    // The typed `ObjectRef` on the task outcome is the read authority: check the
    // length it declares before decoding. `subject_intents.result_ref` is opaque
    // per-writer text (a `file://` locator on this path) and is never parsed.
    if bytes.len() as u64 != outcome_ref.bytes {
        tracing::warn!(
            %intent_id,
            declared = outcome_ref.bytes,
            actual = bytes.len(),
            "never-dispatched outcome length mismatch"
        );
        return;
    }
    let outcome: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::warn!(err=%error, %intent_id, "never-dispatched outcome is not JSON");
            return;
        }
    };
    if outcome.get("kind").and_then(serde_json::Value::as_str)
        != Some("publication_never_dispatched")
    {
        return; // a settled/other terminal outcome is already its own fact
    }
    if let Err(error) = store.record_channel_fact(&shenko_store::channel::NewChannelFact {
        channel: channel.to_string(),
        account: account.to_string(),
        kind: "publication_outcome".to_string(),
        state: "never_dispatched".to_string(),
        subject_ref: Some(intent_id.to_string()),
        detail: serde_json::json!({
            "reason_kind": outcome.get("reason_kind"),
            "reason": outcome.get("reason"),
            "dispatched": outcome.get("dispatched"),
            "effect_status": outcome.get("effect_status"),
        }),
    }) {
        tracing::warn!(err=%error, %intent_id, "never-dispatched fact not recorded");
    }
}

/// Summary of one deterministic retroactive QQ Official unknown-receipt
/// re-evaluation pass.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct QqUnknownReconcileReport {
    pub(crate) scanned: usize,
    pub(crate) settled: usize,
    pub(crate) unchanged: usize,
    pub(crate) settled_operation_ids: Vec<shenko_types::ids::EntityId>,
}

/// Deterministically re-evaluate historical `Reconciling / Unknown`
/// `qq-official` publication operations from their already-sealed
/// `UnknownChannelResponse` receipts.
///
/// Only operations whose sealed response deterministically evaluates to
/// `MessageVerdict::Refused` under current QQ Official rules are settled as
/// `Resolved / Failed / EffectStatus::None` by appending a new deterministic E1
/// receipt (preserving all original receipts untouched). Uncertain, malformed
/// or non-`qq-official` operations are never modified.
pub(crate) fn reconcile_qq_official_unknown_receipts(
    store: &shenko_store::Store,
) -> Result<QqUnknownReconcileReport> {
    use shenko_channel_adapters::qq_official::{
        api::reevaluate_unknown_send_refusal, events::QQ_OFFICIAL_CHANNEL_ID,
    };

    const PAGE_LIMIT: usize = 64;
    const MAX_PAGES: usize = 256;

    let mut report = QqUnknownReconcileReport::default();
    let mut cursor = None;
    for _ in 0..MAX_PAGES {
        let page = store.reconciling_channel_publications(
            QQ_OFFICIAL_CHANNEL_ID,
            cursor,
            PAGE_LIMIT,
        )?;
        for candidate in page.items {
            report.scanned += 1;
            let mut verdict: Option<(
                &shenko_store::channel::SealedUnknownChannelReceipt,
                shenko_types::channel::ChannelReceipt,
            )> = None;
            let mut consistent_refusal = true;
            for entry in &candidate.unknown_receipts {
                let Some(refusal) = reevaluate_unknown_send_refusal(
                    candidate.action,
                    &entry.response,
                    entry.observed_at,
                ) else {
                    consistent_refusal = false;
                    break;
                };
                match &verdict {
                    None => verdict = Some((entry, refusal)),
                    Some((_, existing)) if existing.retcode == refusal.retcode => {}
                    Some(_) => {
                        consistent_refusal = false;
                        break;
                    }
                }
            }
            let Some((original, refusal)) = verdict.filter(|_| consistent_refusal) else {
                report.unchanged += 1;
                continue;
            };
            let operation_id = candidate.operation.operation_id;
            let settled = store.record_publication_reevaluated_refusal(
                operation_id,
                candidate.attempt.attempt_id,
                &original.receipt,
                &refusal,
            )?;
            if settled {
                report.settled += 1;
                report.settled_operation_ids.push(operation_id);
                if let Err(error) = store.record_channel_fact(&shenko_store::channel::NewChannelFact {
                    channel: QQ_OFFICIAL_CHANNEL_ID.to_string(),
                    account: candidate.account.clone(),
                    kind: "publication_outcome".to_string(),
                    state: "rejected".to_string(),
                    subject_ref: Some(operation_id.to_string()),
                    detail: serde_json::json!({
                        "operation_id": operation_id.to_string(),
                        "reevaluated_from_receipt": original.receipt.receipt_id.to_string(),
                        "http_status": original.response.http_status,
                        "retcode": refusal.retcode,
                    }),
                }) {
                    tracing::warn!(err=%error, %operation_id, "reevaluated refusal channel fact not recorded");
                }
            } else {
                report.unchanged += 1;
            }
        }
        let Some(next_cursor) = page.next_cursor else {
            break;
        };
        cursor = Some(next_cursor);
    }
    if report.settled > 0 {
        tracing::info!(
            scanned = report.scanned,
            settled = report.settled,
            unchanged = report.unchanged,
            "re-evaluated historical qq-official unknown receipts into deterministic refusals"
        );
    }
    Ok(report)
}

#[cfg(test)]
mod qq_unknown_reconcile_tests {
    use super::*;
    use shenko_channel_adapters::qq_official::events::QQ_OFFICIAL_CHANNEL_ID;
    use shenko_types::{
        channel::{ChannelAction, ChannelDispatch, UnknownChannelResponse},
        commit::CommitRef,
        evidence::{ObservationLevel, ReconciliationState},
        ids::*,
        object::Digest,
        operation::{AttemptDispatchStage, EffectStatus, OperationOutcome, OperationState},
        output::{ParsedOutput, PublicationTarget},
        subject::{
            Disposition, EventDisposition, GenesisRef, PublicationIntent, StepDecision,
            SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectModelOutcome, SubjectStep,
            SubjectStepState,
        },
        task::{TaskRecord, TaskState},
    };

    fn init_subject(store: &shenko_store::Store) -> Result<EntityId> {
        let agent_id = EntityId::new();
        let branch_id = BranchId::new();
        let genesis_id = EntityId::new();
        let first_step_id = EntityId::new();
        let ledger_id = store.ledger.ledger_id();
        let dummy = store
            .cas
            .seal_object(b"{}", "application/json", "genesis", "json", 1)?
            .object;
        let commit = CommitRef::new(ledger_id, LedgerSeq(0));
        let genesis = SubjectGenesis {
            genesis_id,
            subject_id: agent_id,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: dummy.clone(),
            initial_profile_ref: dummy.clone(),
            home_manifest_ref: dummy.clone(),
            bootstrap_event_ref: dummy.clone(),
            created_commit: commit,
        };
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id,
            branch_id: branch_id.clone(),
            subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration::default(),
            genesis_ref: GenesisRef { ledger_id, genesis_id },
            committed_step_no: 0,
            committed_step_id: None,
            committed_at: commit,
            next_step_id: first_step_id,
            mode: SubjectMode::Active,
            mode_reason_ref: None,
            record_revision: RecordRevision(0),
        };
        let first_step = SubjectStep {
            step_id: first_step_id,
            branch_id,
            step_no: 1,
            expected_parent_commit: commit,
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration::default(),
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
        let root_task =
            TaskRecord::subject_root(head.subject_root_task_id, agent_id, dummy, commit);
        store.initialize_genesis(&genesis, &head, &first_step, &root_task)?;
        Ok(agent_id)
    }

    fn commit_publication_intent(
        store: &Arc<shenko_store::Store>,
        agent: EntityId,
        target: PublicationTarget,
        content: &str,
    ) -> Result<EntityId> {
        let (head, mut step) = store.load_subject(agent)?;
        let initial_revision = step.record_revision.0;
        let ledger = shenko_context_policy::WindowLedger::new(Arc::new(
            shenko_context_policy::StoreWindowLog::new(
                Arc::clone(store),
                EntityId(head.branch_id.0),
            ),
        ));
        let profile = Digest::blake3(b"qq400-reconcile-profile");
        ledger.rebind_model(1, &profile.0)?;
        let window = ledger.current()?;
        let staged = store.stage_subject_inputs(&head, &step, &[])?;
        let input_raw_event_ids: Vec<_> = staged.iter().map(|record| record.event_id).collect();
        let events = staged
            .iter()
            .map(|record| {
                serde_json::from_str::<serde_json::Value>(&record.data)
                    .map(|data| data["inbox_event"].clone())
            })
            .collect::<serde_json::Result<Vec<_>>>()?;
        let plan = serde_json::json!({
            "schema_version": 12,
            "reconciliation_docket": [],
            "step_id": step.step_id,
            "step_no": step.step_no,
            "events": events,
            "provider_selection": {
                "schema_version": 1, "binding": null, "model": null,
                "profile_id": null, "profile_revision": null,
                "credential_fingerprint": null, "resource_domain_id": null,
                "serializer_revision": null
            },
            "request_id": "00000000-0000-0000-0000-000000000000",
            "provider_binding": null,
            "semantic_wait": null,
            "identity": null,
            "identity_provider_revision": "shenko.identity/default@1",
            "context": {
                "source": {
                    "scope_id": EntityId(head.branch_id.0),
                    "source_commit_seq": store.current_commit_seq()?,
                    "leaf_seq": store.session_leaf_seq(EntityId(head.branch_id.0))?,
                    "input_raw_event_ids": input_raw_event_ids,
                    "window_id": window.id,
                    "window_generation": window.generation,
                    "model_generation": 1
                },
                "profile_digest": profile,
                "estimated_input_tokens": null,
                "budget_input_tokens": null,
                "trigger_budget_input_tokens": null,
                "budget_provenance": "qq400 reconcile fixture",
                "reserved_output_tokens": 4096,
                "unfinished_call_ids": [],
                "capabilities": null,
                "observed_input_tokens": null,
                "token_counter": "heuristic:cjk-1-other-4@1; not a provider tokenizer",
                "policy_contract": shenko_context_policy::CONTRACT_VERSION,
                "selection": {
                    "outcome": "unavailable",
                    "reason": "store_fixture_without_model_capabilities"
                }
            },
            "payload": {
                "system_prompt": "qq400 reconcile fixture",
                "messages": [],
                "max_tokens": 4096,
                "tools": []
            }
        });
        step.state = SubjectStepState::Preparing;
        step.record_revision = RecordRevision(initial_revision + 1);
        step.input_plan_ref = Some(
            store
                .cas
                .seal_object(
                    &serde_json::to_vec(&plan)?,
                    "application/json",
                    "input_plans",
                    "subject_step_input",
                    12,
                )?
                .object,
        );
        store.upsert_step(&step, &head, RecordRevision(initial_revision))?;

        step.state = SubjectStepState::AwaitingModel;
        step.record_revision = RecordRevision(initial_revision + 2);
        step.active_request_id = Some(EntityId::new());
        store.upsert_step(&step, &head, RecordRevision(initial_revision + 1))?;

        step.state = SubjectStepState::ResultRecorded;
        step.record_revision = RecordRevision(initial_revision + 3);
        step.model_result_ref = Some(
            store
                .cas
                .seal_object("sending".as_bytes(), "text/plain", "test", "raw", 1)?
                .object,
        );
        step.model_outcome_ref = Some(
            store
                .cas
                .seal_object(
                    &serde_json::to_vec(&SubjectModelOutcome {
                        schema_version: 2,
                        tool_calls: vec![],
                        request_id: step.active_request_id.unwrap(),
                        result_ref: step.model_result_ref.clone().unwrap(),
                        stop_reason: "end_turn".into(),
                        raw_response: r#"{"fixture":true,"stop_reason":"end_turn"}"#.into(),
                        usage: None,
                    })?,
                    "application/json",
                    "model_outcomes",
                    "SubjectModelOutcome",
                    2,
                )?
                .object,
        );
        store.upsert_step(&step, &head, RecordRevision(initial_revision + 2))?;

        let intent_id = EntityId::new();
        let next = EntityId::new();
        let decision = StepDecision {
            schema_version: 8,
            output: ParsedOutput {
                direct_input_ids: Vec::new(),
                schema_version: 5,
                step_id: step.step_id,
                raw_ref: step.model_result_ref.clone().unwrap(),
                text: "sending".into(),
                controls: vec![],
            },
            identity_intent: None,
            step_id: step.step_id,
            input_plan_ref: step.input_plan_ref.clone().unwrap(),
            model_result_ref: step.model_result_ref.clone(),
            applied_steering_refs: vec![],
            event_dispositions: vec![EventDisposition {
                event_id: step.step_id,
                disposition: Disposition::Acknowledged,
                reason: None,
                priority: None,
                review_after: None,
            }],
            delegated_task_intents: vec![],
            child_dialogue_intents: vec![],
            memory_intents: vec![],
            policy_intents: vec![],
            publication_intents: vec![PublicationIntent {
                intent_id,
                target,
                content: content.to_string(),
                reply_grant_id: None,
            }],
            pending_obligations: vec![],
            attention_policy: None,
            evidence_refs: vec![],
            unknown_acknowledgements: vec![],
            successor_step_id: next,
        };
        step.decision_ref = Some(
            store
                .cas
                .seal_object(
                    &serde_json::to_vec(&decision)?,
                    "application/json",
                    "decisions",
                    "StepDecision",
                    8,
                )?
                .object,
        );
        step.state = SubjectStepState::Committed;
        step.record_revision = RecordRevision(step.record_revision.0 + 1);
        store.commit_step_and_advance_head(&step, &head, next)?;
        Ok(intent_id)
    }

    fn qq_send_dispatch(channel_id: &str) -> ChannelDispatch {
        ChannelDispatch {
            channel: QQ_OFFICIAL_CHANNEL_ID.to_string(),
            action: ChannelAction::Send,
            platform_action: "send_channel_message".to_string(),
            params: serde_json::json!({ "channel_id": channel_id, "msg_seq": 1 }),
            account: "qq:102000001".to_string(),
            tenant: None,
            conversation: Some(channel_id.to_string()),
            attachments: vec![],
            contract_digest: Digest::blake3(b"qq-official-send-contract"),
            acceptance_predicate: "qq_official_message_id_timestamp".to_string(),
            echo: None,
        }
    }

    #[test]
    fn reevaluates_historical_qq_http_400_and_preserves_truly_uncertain_and_napcat() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-qq400-reconcile-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(shenko_store::Store::open(dir.join("store.db"), dir.join("cas"))?);
        let agent = init_subject(&store)?;
        store.start_subject_dispatcher()?;

        // 1. Historical QQ Official HTTP 400 with err_code=40022001 + legacy code=11263
        let qq_400_id = commit_publication_intent(
            &store,
            agent,
            PublicationTarget::new(QQ_OFFICIAL_CHANNEL_ID, "qqo-channel", "ch-missing", "qq:102000001"),
            "hello missing guild channel",
        )?;
        let armed_400 = store.arm_publication(qq_400_id, &qq_send_dispatch("ch-missing"))?.unwrap();
        let legacy_400_body = serde_json::json!({
            "code": 11263,
            "err_code": 40022001,
            "message": "channel not found",
            "trace_id": "trace-legacy-400"
        });
        store.record_publication_unknown(
            &armed_400,
            "Send HTTP 400: conflicting platform codes",
            Some(Box::new(UnknownChannelResponse {
                http_status: 400,
                provider_message_id: None,
                raw: legacy_400_body.clone(),
            })),
        )?;

        // 2. Truly uncertain QQ HTTP 500
        let qq_500_id = commit_publication_intent(
            &store,
            agent,
            PublicationTarget::new(QQ_OFFICIAL_CHANNEL_ID, "qqo-channel", "ch-500", "qq:102000001"),
            "hello 500",
        )?;
        let armed_500 = store.arm_publication(qq_500_id, &qq_send_dispatch("ch-500"))?.unwrap();
        store.record_publication_unknown(
            &armed_500,
            "Send HTTP 500: no synchronous success status for this action",
            Some(Box::new(UnknownChannelResponse {
                http_status: 500,
                provider_message_id: None,
                raw: serde_json::json!({"err_code": 40022001, "message": "upstream 500"}),
            })),
        )?;

        // 3. Truly uncertain QQ transport timeout (no HTTP response)
        let qq_timeout_id = commit_publication_intent(
            &store,
            agent,
            PublicationTarget::new(QQ_OFFICIAL_CHANNEL_ID, "qqo-channel", "ch-timeout", "qq:102000001"),
            "hello timeout",
        )?;
        let armed_timeout = store.arm_publication(qq_timeout_id, &qq_send_dispatch("ch-timeout"))?.unwrap();
        store.record_publication_unknown(&armed_timeout, "request timed out", None)?;

        // 4. Truly uncertain QQ HTTP 400 with empty body
        let qq_empty_id = commit_publication_intent(
            &store,
            agent,
            PublicationTarget::new(QQ_OFFICIAL_CHANNEL_ID, "qqo-channel", "ch-empty", "qq:102000001"),
            "hello empty",
        )?;
        let armed_empty = store.arm_publication(qq_empty_id, &qq_send_dispatch("ch-empty"))?.unwrap();
        store.record_publication_unknown(
            &armed_empty,
            "Send HTTP 400: client error without a refusal code",
            Some(Box::new(UnknownChannelResponse {
                http_status: 400,
                provider_message_id: None,
                raw: serde_json::json!({}),
            })),
        )?;

        // 5. Deprecated NapCat send_group_msg unknown operation (non-qq-official)
        let napcat_id = commit_publication_intent(
            &store,
            agent,
            PublicationTarget::new("qq", "group", "123456", "qq:99999"),
            "hello napcat",
        )?;
        let armed_napcat = store
            .arm_publication(
                napcat_id,
                &ChannelDispatch {
                    channel: "qq".to_string(),
                    action: ChannelAction::Send,
                    platform_action: "send_group_msg".to_string(),
                    params: serde_json::json!({ "group_id": 123456 }),
                    account: "qq:99999".to_string(),
                    tenant: None,
                    conversation: Some("123456".to_string()),
                    attachments: vec![],
                    contract_digest: Digest::blake3(b"napcat-send-contract"),
                    acceptance_predicate: "onebot_retcode_zero".to_string(),
                    echo: None,
                },
            )?
            .unwrap();
        store.record_publication_unknown(
            &armed_napcat,
            "napcat disconnected",
            Some(Box::new(UnknownChannelResponse {
                http_status: 400,
                provider_message_id: None,
                raw: legacy_400_body.clone(),
            })),
        )?;

        // Move intents to 'unknown' via normal reconciliation first (matching production state).
        store.reconcile_subject_publications()?;
        let original_400_receipts = store.external_operation_evidence(qq_400_id)?;
        assert_eq!(original_400_receipts.len(), 1);
        let original_receipt = original_400_receipts[0].clone();

        // Run retroactive deterministic re-evaluation + subject publication settlement.
        let report = reconcile_qq_official_unknown_receipts(&store)?;
        assert_eq!(report.settled, 1);
        assert_eq!(report.settled_operation_ids, vec![qq_400_id]);
        // qq_500 and qq_empty were scanned with UnknownChannelResponse and left unchanged;
        // qq_timeout had no UnknownChannelResponse; napcat is non-qq-official.
        assert_eq!(report.unchanged, 2);
        store.reconcile_subject_publications()?;

        // Verify QQ 400 operation, attempt, receipts, reconciliation case, task, intent and tool_result.
        let op_400 = store.get_operation(qq_400_id)?.unwrap();
        assert_eq!(op_400.state, OperationState::Resolved);
        assert_eq!(op_400.outcome, Some(OperationOutcome::Failed));
        assert_eq!(op_400.effect_status, EffectStatus::None);
        assert!(!op_400.outcome_conflict);

        let att_400 = store.external_operation_attempt(qq_400_id)?;
        assert_eq!(att_400.dispatch_stage, AttemptDispatchStage::Ended);

        let receipts_400 = store.external_operation_evidence(qq_400_id)?;
        assert_eq!(receipts_400.len(), 2, "original receipt must be preserved and refusal receipt appended");
        assert_eq!(receipts_400[0].receipt_id, original_receipt.receipt_id);
        assert_eq!(receipts_400[0].raw_ref, original_receipt.raw_ref);
        assert_eq!(receipts_400[1].observation_level, Some(ObservationLevel::TransportWritten));
        let new_receipt_json: shenko_types::channel::ChannelReceipt =
            serde_json::from_slice(&store.cas.read_object(&receipts_400[1].raw_ref.digest)?)?;
        assert!(!new_receipt_json.accepted);
        assert_eq!(new_receipt_json.retcode, 40022001);
        assert_eq!(new_receipt_json.status, "400");
        assert_eq!(new_receipt_json.raw, legacy_400_body);

        let cases_400 = store.reconciliation_cases_for_operation(qq_400_id)?;
        assert_eq!(cases_400.len(), 1);
        assert_eq!(cases_400[0].state, ReconciliationState::Resolved);
        assert!(cases_400[0].evidence_refs.contains(&original_receipt.receipt_id));
        assert!(cases_400[0].evidence_refs.contains(&receipts_400[1].receipt_id));

        let task_400 = store.external_task(qq_400_id)?;
        assert!(matches!(task_400.state, TaskState::Terminal { .. }));

        let intent_state = store
            .committed_intents(Some("publication"), None, 16)?
            .into_iter()
            .find(|intent| intent.intent_id == qq_400_id)
            .expect("settled qq 400 publication intent must be readable")
            .state;
        assert_eq!(intent_state, "settled");

        let conn = rusqlite::Connection::open(dir.join("store.db"))?;
        let receipt_tool_results: i64 = conn.query_row(
            "SELECT COUNT(*) FROM session_events
             WHERE event_type='tool_result'
               AND json_extract(data,'$.intent_id')=?1
               AND json_extract(data,'$.evidence.kind')='publication_receipt'",
            [qq_400_id.to_string()],
            |row| row.get(0),
        )?;
        drop(conn);
        assert_eq!(receipt_tool_results, 1);

        // Verify idempotency: re-running produces 0 new settlements and 0 duplicate receipts.
        let second = reconcile_qq_official_unknown_receipts(&store)?;
        assert_eq!(second.settled, 0);
        assert!(second.settled_operation_ids.is_empty());
        store.reconcile_subject_publications()?;
        assert_eq!(store.external_operation_evidence(qq_400_id)?.len(), 2);
        assert_eq!(store.get_operation(qq_400_id)?.unwrap().record_revision, op_400.record_revision);

        // Verify all uncertain / non-qq-official operations stay Reconciling / Unknown untouched.
        for untouched_id in [qq_500_id, qq_timeout_id, qq_empty_id, napcat_id] {
            let op = store.get_operation(untouched_id)?.unwrap();
            assert_eq!(op.state, OperationState::Reconciling, "operation {untouched_id} must stay reconciling");
            assert_eq!(op.effect_status, EffectStatus::Unknown, "operation {untouched_id} must stay unknown");
            assert_eq!(op.outcome, None);
            assert_eq!(store.external_operation_evidence(untouched_id)?.len(), 1);
            let cases = store.reconciliation_cases_for_operation(untouched_id)?;
            assert_eq!(cases.len(), 1);
            assert_eq!(cases[0].state, ReconciliationState::Open);
        }

        drop(store);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
