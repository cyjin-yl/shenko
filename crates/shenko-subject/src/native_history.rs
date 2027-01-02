//! 把同一请求的原生调用和已观察到的回执投影为连续的 assistant/tool 消息。
use std::collections::{BTreeMap, HashMap, HashSet};
use shenko_broker::request::{InferenceMessage, InferencePart};
use shenko_context_policy::{CallStatus, HistoryItem, HistorySource, ItemKind, NativeToolFact, Projected};
use shenko_store::{NativeToolReceiptLookup, Store};
use shenko_types::{error::ShenkoError, ids::EntityId};

#[derive(Default)]
struct Turn<'a> {
    assistant: Option<(usize, &'a HistoryItem)>,
    calls: HashMap<EntityId, HistoryItem>,
    results: HashMap<EntityId, (usize, &'a HistoryItem)>,
}

#[derive(Default)]
pub(super) struct NativeMessages {
    consumed: HashSet<usize>,
    ready: BTreeMap<usize, Vec<InferenceMessage>>,
    fresh_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UnansweredExecutedReceipt {
    /// The tool result was already delivered in an earlier step and has since
    /// left or been compacted out of the current context window.
    OutsideCurrentWindow {
        result_seq: u64,
        failed_reason: Option<String>,
    },
    /// The operation and T2 settlement have persisted the result; it is queued
    /// to be delivered to the subject in a subsequent turn.
    QueuedForNextTurn { failed_reason: Option<String> },
    /// The call settled without a queued `task_result` (e.g. refused/parked
    /// before arming or settled on an ancestor branch after a fork).
    SettledWithoutQueuedReceipt,
}

fn classify_executed_unanswered(
    call: &HistoryItem,
    fact: &NativeToolFact,
    ok: bool,
    history: &dyn HistorySource,
    receipt_context: Option<(&Store, EntityId)>,
) -> Result<UnansweredExecutedReceipt, ShenkoError> {
    let Some((store, branch)) = receipt_context else {
        // Without a store/branch handle we cannot prove a result is queued for
        // delivery on this branch; never falsely promise next-turn delivery.
        return Ok(UnansweredExecutedReceipt::SettledWithoutQueuedReceipt);
    };
    let leaf = history.leaf_seq().map_err(super::storage)?.unwrap_or(call.at.seq);
    match store.native_tool_receipt_status(branch, fact.exchange.action_id, call.at.seq, leaf)? {
        NativeToolReceiptLookup::DeliveredInHistory {
            result_seq,
            failed_reason,
        } => Ok(UnansweredExecutedReceipt::OutsideCurrentWindow {
            result_seq,
            failed_reason: (!ok).then_some(failed_reason).flatten(),
        }),
        NativeToolReceiptLookup::QueuedOnBranch { failed_reason } => {
            Ok(UnansweredExecutedReceipt::QueuedForNextTurn {
                failed_reason: (!ok).then_some(failed_reason).flatten(),
            })
        }
        NativeToolReceiptLookup::SettledWithoutQueuedDelivery => {
            Ok(UnansweredExecutedReceipt::SettledWithoutQueuedReceipt)
        }
    }
}

/// What the subject reads in the place of a call whose result is not in its
/// history. Without it the model takes the call for lost and sends it again.
fn unanswered(
    call: &HistoryItem,
    fact: &NativeToolFact,
    executed_receipt: Option<&UnansweredExecutedReceipt>,
) -> String {
    let status = match &call.kind { ItemKind::ToolCall { status, .. } => *status, _ => CallStatus::Unknown };
    let task_id = fact.exchange.action_id;
    let (title, state): (&str, String) = match status {
        CallStatus::Pending => (
            "结果还没回来",
            "它在后台进行，结果到了会接在这次调用后面给你；再调用一次就会再做一遍。".into(),
        ),
        CallStatus::Executed { ok: true } => match executed_receipt {
            Some(UnansweredExecutedReceipt::OutsideCurrentWindow { result_seq, .. }) => (
                "已经执行完，正文已不在当前窗口",
                format!(
                    "它在更早窗口已完成（回执 seq={result_seq}），结果正文已不在当前上下文窗口；如需查看原文可用 history.inspect 按 task_id={task_id}（或 seq={result_seq}）查阅，不必重调。"
                ),
            ),
            Some(UnansweredExecutedReceipt::QueuedForNextTurn { .. }) => (
                "已经执行完，结果正在排队送达",
                format!(
                    "结果正文已落盘，正在队列中等待下一轮送达给你，不需要重复调用（task_id={task_id}）。"
                ),
            ),
            Some(UnansweredExecutedReceipt::SettledWithoutQueuedReceipt) | None => (
                "已经执行完，正文不在当前窗口",
                format!(
                    "它已完成且当前分支没有待送达回执；如需核查可用 history.inspect 按 task_id={task_id} 查阅，不必重调。"
                ),
            ),
        },
        CallStatus::Executed { ok: false } => match executed_receipt {
            Some(UnansweredExecutedReceipt::OutsideCurrentWindow {
                result_seq,
                failed_reason,
            }) => {
                let reason_note = failed_reason
                    .as_deref()
                    .map(|r| format!("；原因：{r}"))
                    .unwrap_or_default();
                (
                    "没有成功，详情已不在当前窗口",
                    format!(
                        "它在更早窗口已失败（回执 seq={result_seq}{reason_note}），失败正文已不在当前上下文窗口；如需查看完整报错可用 history.inspect 按 task_id={task_id}（或 seq={result_seq}）查阅，不必重调。"
                    ),
                )
            }
            Some(UnansweredExecutedReceipt::QueuedForNextTurn { failed_reason }) => {
                let reason_note = failed_reason
                    .as_deref()
                    .map(|r| format!("（原因：{r}）"))
                    .unwrap_or_default();
                (
                    "没有成功，失败回执正在排队送达",
                    format!(
                        "失败回执已落盘{reason_note}，正在队列中等待下一轮送达给你，不需要为看报错重复调用（task_id={task_id}）。"
                    ),
                )
            }
            Some(UnansweredExecutedReceipt::SettledWithoutQueuedReceipt) | None => (
                "没有成功",
                format!(
                    "这次调用已失败结束，当前分支不会再有后续待送达回执；如需核查可查看运行错误记录或用 history.inspect 按 task_id={task_id} 查阅，不必盲目重调。"
                ),
            ),
        },
        CallStatus::Cancelled => (
            "已经取消",
            "它没有做完，也不会再有结果。".into(),
        ),
        CallStatus::Unknown | CallStatus::AcknowledgedUnknown => (
            "外部结果未知",
            "没拿到确定的成功或失败回执（可能是超时、连接中断、远端返回不明确或运行中断），实际是否生效还不清楚。先查看待确认事项里的收据诊断或外部现状，再决定后续处理，不要盲目用相同参数重试。".into(),
        ),
    };
    format!("[你自己的工具调用，{title}] {}（{}），参数是 {}。{state}", fact.name, fact.provider_id, call.text)
}

impl NativeMessages {
    pub(super) fn take(&mut self, index: usize) -> Option<Vec<InferenceMessage>> {
        self.consumed.contains(&index).then(|| self.ready.remove(&index).unwrap_or_default())
    }

    pub(super) fn fresh_tokens(&self) -> u32 { self.fresh_tokens }

    pub(super) fn collect(
        projection: &[Projected],
        history: &dyn HistorySource,
        receipt_context: Option<(&Store, EntityId)>,
        fresh: &HashSet<EntityId>,
        native: bool,
    ) -> Result<Self, ShenkoError> {
        let mut out = Self::default();
        if !native { return Ok(out); }
        let mut turns: HashMap<EntityId, Turn<'_>> = HashMap::new();
        for (i, projected) in projection.iter().enumerate() {
            let Projected::Event(item) = projected else { continue; };
            if let Some(fact) = &item.native_tool {
                let turn = turns.entry(fact.exchange.request_id).or_default();
                match item.kind {
                    ItemKind::ToolCall { .. } => { turn.calls.insert(fact.exchange.action_id, item.clone()); }
                    ItemKind::ToolResult { .. } => {
                        // 同一 T2 可再次呈现，Unknown 的后续结算也会有独立回执。
                        turn.results.insert(fact.exchange.action_id, (i, item));
                    }
                    _ => return Err(ShenkoError::conflict("native fact has the wrong history role")),
                }
                out.consumed.insert(i);
            } else if let Some(request) = item.assistant_request {
                turns.entry(request).or_default().assistant = Some((i, item));
            }
        }
        for (_, mut turn) in turns {
            if turn.results.is_empty() && turn.calls.is_empty() { continue; }
            // 经窗口裁剪后，首次呈现的真实回执仍须连回该分支、该窗口内的原调用。
            for (&id, (_, result)) in &turn.results {
                if let std::collections::hash_map::Entry::Vacant(entry) = turn.calls.entry(id) {
                    let raw_id = EntityId::derived("shenko.native-call-fact.v1", id.0.as_bytes());
                    let call = history.read_event(raw_id).map_err(super::storage)?
                        .filter(|call| call.at.seq < result.at.seq && matches!(call.kind, ItemKind::ToolCall { .. }))
                        .ok_or_else(|| ShenkoError::conflict("tool receipt has no original call in this branch"))?;
                    entry.insert(call);
                }
            }
            let mut calls: Vec<_> = turn.calls.into_values().collect();
            calls.sort_by_key(|call| call.at.seq);
            let mut assistant = Vec::new();
            let mut results = Vec::new();
            let mut pending = Vec::new();
            for call in calls {
                let fact = call.native_tool.as_ref().ok_or_else(|| ShenkoError::conflict("missing original tool identity"))?;
                let Some((index, result)) = turn.results.remove(&fact.exchange.action_id) else {
                    // 暂无回执的动作不能作为未配对的 toolCall 发给 SDK，SDK 会为它补造错误结果。
                    let executed_receipt = match &call.kind {
                        ItemKind::ToolCall { status: CallStatus::Executed { ok }, .. } => Some(
                            classify_executed_unanswered(&call, fact, *ok, history, receipt_context)?,
                        ),
                        _ => None,
                    };
                    pending.push((
                        call.at.seq,
                        InferenceMessage::text("user", unanswered(&call, fact, executed_receipt.as_ref())),
                    ));
                    continue;
                };
                let Some(NativeToolFact { exchange, provider_id, name, is_error: Some(is_error), .. }) = result.native_tool.as_deref() else {
                    return Err(ShenkoError::conflict("missing native tool receipt"));
                };
                if *exchange != fact.exchange || *provider_id != fact.provider_id || *name != fact.name || result.at.seq <= call.at.seq {
                    return Err(ShenkoError::conflict("tool receipt does not match its original call"));
                }
                // 参数不是合法 JSON 时，只能回放被拒绝的原串。
                let arguments = match serde_json::from_str(&call.text) {
                    Ok(value) => value,
                    Err(_) if *is_error => serde_json::Value::String(call.text),
                    Err(_) => return Err(ShenkoError::conflict("successful tool call has invalid original arguments")),
                };
                let invocation = InferencePart::ToolCall { id: provider_id.clone(), name: name.clone(), arguments };
                let receipt = InferenceMessage { role: "tool".into(), parts: vec![InferencePart::ToolResult {
                    tool_call_id: provider_id.clone(), tool_name: name.clone(), content: result.text.clone(), is_error: *is_error }] };
                if fresh.contains(&result.at.event_id) {
                    out.fresh_tokens = out.fresh_tokens.saturating_add(super::json_tokens(&invocation))
                        .saturating_add(super::text_message_tokens(std::slice::from_ref(&receipt)));
                }
                assistant.push(invocation);
                results.push((index, receipt));
            }
            results.sort_by_key(|(index, _)| *index);
            if let Some(&(anchor, _)) = results.last() {
                if let Some((index, original)) = turn.assistant {
                    out.consumed.insert(index);
                    if !original.text.is_empty() {
                        let part = if matches!(original.kind, ItemKind::AssistantReasoning) {
                            InferencePart::Thinking { text: original.text.clone() }
                        } else { InferencePart::text(original.text.clone()) };
                        assistant.insert(0, part);
                    }
                }
                let messages = out.ready.entry(anchor).or_default();
                messages.push(InferenceMessage { role: "assistant".into(), parts: assistant });
                messages.extend(results.into_iter().map(|(_, message)| message));
            }
            for (seq, observation) in pending {
                if let Some(index) = projection.iter().position(|entry| matches!(entry, Projected::Event(item) if item.at.seq == seq)) {
                    out.ready.entry(index).or_default().push(observation);
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_context_policy::{ItemRef, NativeExchange, StorageError};
    use shenko_types::{
        commit::CommitRef,
        evidence::{DecodeStatus, EvidenceReceipt, ObservationLevel},
        ids::{BranchId, ControllerEpoch, LedgerSeq, RecordRevision, RuntimeGeneration, TaskRevision},
        object::{ArtifactRef, SchemaRef, VersionRef},
        operation::{
            AttemptDispatchStage, AttemptRecord, AuthorityRef, EffectStatus, OperationContractRef,
            OperationOutcome, OperationRecord, OperationState,
        },
        store::WriteBatch,
        subject::{
            GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep,
            SubjectStepState,
        },
        task::{
            DispatchEligibility, ImplementationRef, TaskOwner, TaskRecord, TaskResult, TaskState,
        },
    };

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// HistorySource guard whose `call_items` panics to prove S0 projection
    /// never performs an O(total history) full-history scan.
    struct NoFullScanHistory {
        leaf: u64,
    }

    impl HistorySource for NoFullScanHistory {
        fn read_range(&self, _from: u64, _to: u64) -> Result<Vec<HistoryItem>, StorageError> {
            Ok(Vec::new())
        }

        fn read_event(&self, _event_id: EntityId) -> Result<Option<HistoryItem>, StorageError> {
            Ok(None)
        }

        fn leaf_seq(&self) -> Result<Option<u64>, StorageError> {
            Ok(Some(self.leaf))
        }

        fn call_items(&self, _through: u64) -> Result<Vec<HistoryItem>, StorageError> {
            panic!("S0 native_history must never scan full call_items(leaf)");
        }
    }

    fn init_real_store() -> (TempDir, Store, SubjectBranchHead, SubjectStep) {
        let root = std::env::temp_dir().join(format!("shenko-native-hist-{}", EntityId::new()));
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(root.join("store.db"), root.join("cas")).unwrap();
        let agent = EntityId::new();
        let ledger_id = store.ledger.ledger_id();
        let precommit = CommitRef::new(ledger_id, LedgerSeq::ZERO);
        let obj = store
            .cas
            .seal_object(b"seed", "text/plain", "test", "raw", 1)
            .unwrap()
            .object;
        let first_id = EntityId::new();
        let genesis = SubjectGenesis {
            genesis_id: EntityId::new(),
            subject_id: agent,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: obj.clone(),
            initial_profile_ref: obj.clone(),
            home_manifest_ref: obj.clone(),
            bootstrap_event_ref: obj.clone(),
            created_commit: precommit,
        };
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id: agent,
            branch_id: BranchId::new(),
            subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration("fixture-gen".into()),
            genesis_ref: GenesisRef {
                ledger_id,
                genesis_id: genesis.genesis_id,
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
        let root_task = TaskRecord::subject_root(head.subject_root_task_id, agent, obj, precommit);
        store
            .initialize_genesis(&genesis, &head, &first, &root_task)
            .unwrap();
        store.start_subject_dispatcher().unwrap();
        let stored_head: SubjectBranchHead = {
            let conn = rusqlite::Connection::open(root.join("store.db")).unwrap();
            let raw: String = conn
                .query_row(
                    "SELECT data FROM subject_branch_heads WHERE agent_id=?1",
                    [agent.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            serde_json::from_str(&raw).unwrap()
        };
        (TempDir(root), store, stored_head, first)
    }

    fn settle_native_task(
        store: &Store,
        head: &SubjectBranchHead,
        step_id: EntityId,
        kind: &str,
        outcome: OperationOutcome,
        normalized: serde_json::Value,
    ) -> TaskResult {
        let commit = CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO);
        let input_ref = store
            .cas
            .seal_object(b"{\"op\":\"read\"}", "application/json", "test", "input", 1)
            .unwrap()
            .object;
        let task = TaskRecord {
            record_schema_version: 1,
            task_id: EntityId::new(),
            task_revision: TaskRevision(1),
            record_revision: RecordRevision(1),
            agent_id: head.agent_id,
            conversation_id: head.agent_id,
            owner: TaskOwner::Conversation { id: head.agent_id },
            background: false,
            kind: kind.into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: head.agent_id,
                artifact_digest: input_ref.digest.clone(),
                registry_revision: 1,
            },
            input_ref: input_ref.clone(),
            state: TaskState::Pending { checkpoint_ref: None },
            abort_request: None,
            memos: serde_json::Map::from_iter([
                (shenko_store::child::NATIVE_CHILD.into(), serde_json::json!(true)),
                (shenko_store::child::NATIVE_INPUT.into(), serde_json::json!("object")),
                ("subject_branch_id".into(), serde_json::json!(EntityId(head.branch_id.0))),
            ]),
            residual_case_ids: vec![],
            created_by_step_id: Some(step_id),
            dispatch_eligibility: DispatchEligibility::Ready,
            no_progress_crashes: 0,
            first_run_at: None,
            terminal_at: None,
            created_commit: commit,
            updated_commit: commit,
        };
        let mut batch = WriteBatch::new();
        batch.task_upserts.push(task.clone());
        store.commit(batch).unwrap();
        let claim = store
            .claim_native_task(task.task_id, task.implementation_ref.clone(), false)
            .unwrap()
            .expect("claim");
        let version_ref = VersionRef {
            artifact: ArtifactRef {
                digest: input_ref.digest.clone(),
                locator: "cas://fixture".into(),
            },
            symbol: kind.into(),
            schema: SchemaRef {
                name: kind.into(),
                major: 1,
                digest: input_ref.digest.clone(),
            },
        };
        let mut op = OperationRecord {
            record_schema_version: 1,
            operation_id: claim.operation_id,
            record_revision: RecordRevision(0),
            task_id: claim.task.task_id,
            logical_key: format!("{kind}/{}", claim.task.task_id),
            operation_name: kind.into(),
            input_schema_version: 1,
            output_schema_version: 1,
            final_input_ref: input_ref.clone(),
            input_digest: input_ref.digest.clone(),
            contract_ref: OperationContractRef {
                plugin_id: head.agent_id,
                artifact_digest: input_ref.digest.clone(),
                contract_digest: input_ref.digest.clone(),
                receipt_reader_ref: version_ref.clone(),
            },
            resource_bindings_ref: input_ref.clone(),
            authority_ref: AuthorityRef {
                delegation_id: claim.task.task_id,
                delegation_revision: RecordRevision(1),
                decision_ref: EntityId::new(),
            },
            acceptance_predicate_ref: input_ref.clone(),
            retry_contract_ref: input_ref.clone(),
            checkpoint_scope_ref: None,
            state: OperationState::InFlight,
            outcome: None,
            outcome_conflict: false,
            effect_status: EffectStatus::Unknown,
            retry_of: None,
            compensates: None,
            possible_duplicate_of: vec![],
            prepared_commit: commit,
            evidence_through: None,
        };
        let mut attempt = AttemptRecord {
            record_schema_version: 1,
            attempt_id: EntityId::new(),
            operation_id: claim.operation_id,
            attempt_no: 1,
            invocation_id: claim.invocation.invocation_id,
            worker_id: claim.invocation.worker_id,
            node_id: claim.invocation.node_id,
            epoch: claim.invocation.epoch,
            implementation_ref: version_ref,
            dispatch_stage: AttemptDispatchStage::Armed,
            armed_commit: commit,
            provider_handle: None,
            provider_idempotency: None,
            transport_ref: None,
            started_at: Some(chrono::Utc::now()),
            last_observed_at: Some(chrono::Utc::now()),
            final_receipt_id: None,
        };
        assert!(store.arm_external_operation(&claim.invocation, &mut op, &mut attempt).unwrap().is_none());
        let norm_bytes = serde_json::to_vec(&normalized).unwrap();
        let raw_ref = store
            .cas
            .seal_object(&norm_bytes, "application/json", "test", "raw", 1)
            .unwrap()
            .object;
        let receipt = EvidenceReceipt {
            record_schema_version: 1,
            receipt_id: EntityId::new(),
            operation_id: Some(op.operation_id),
            attempt_id: Some(attempt.attempt_id),
            source_id: kind.into(),
            source_instance_id: "fixture".into(),
            source_event_key: None,
            producer_epoch: None,
            producer_schema_version: Some("1".into()),
            raw_ref: raw_ref.clone(),
            decoder_ref: None,
            decode_status: DecodeStatus::Decoded,
            observation_level: Some(ObservationLevel::RemoteCompleted),
            normalized_ref: Some(raw_ref),
            observed_at: Some(chrono::Utc::now()),
            received_commit: attempt.armed_commit,
        };
        let resolved = store
            .record_external_evidence(
                op.operation_id,
                attempt.attempt_id,
                receipt,
                Some(outcome),
                EffectStatus::None,
            )
            .unwrap();
        store
            .complete_native_task(&claim, &resolved)
            .unwrap()
            .expect("task result")
    }

    fn make_call(seq: u64, request_id: EntityId, action_id: EntityId, name: &str, status: CallStatus) -> HistoryItem {
        HistoryItem {
            readable_in_full: true,
            images: Vec::new(),
            native_tool: Some(Box::new(NativeToolFact {
                task_kind: Some(name.into()),
                exchange: NativeExchange {
                    step_id: EntityId::new(),
                    request_id,
                    action_id,
                },
                provider_id: format!("call_{seq}"),
                name: name.into(),
                is_error: None,
            })),
            assistant_request: None,
            operation_id: None,
            conversation_key: None,
            at: ItemRef {
                seq,
                event_id: EntityId::derived("shenko.native-call-fact.v1", action_id.0.as_bytes()),
            },
            kind: ItemKind::ToolCall {
                call_id: action_id.to_string(),
                tool: name.into(),
                args_ref: String::new(),
                status,
            },
            text: "{\"op\":\"read\"}".into(),
            tokens: 10,
        }
    }

    fn message_text(msg: &InferenceMessage) -> String {
        match msg.parts.first() {
            Some(InferencePart::Text { text }) => text.clone(),
            _ => String::new(),
        }
    }

    #[test]
    fn unanswered_distinguishes_queued_delivery_vs_rolled_out_window_and_surfaces_failed_reason() {
        let (dir, store, head, first_step) = init_real_store();
        let db_path = dir.0.join("store.db");
        let branch = EntityId(head.branch_id.0);
        let req = EntityId::new();

        // (i) Settled and genuinely queued in inbox_events on the active branch (ok + failed).
        let queued_ok = settle_native_task(
            &store,
            &head,
            first_step.step_id,
            "context.notebook",
            OperationOutcome::Succeeded,
            serde_json::json!({"ok": true}),
        );
        let queued_fail = settle_native_task(
            &store,
            &head,
            first_step.step_id,
            "bash",
            OperationOutcome::Failed,
            serde_json::json!({
                "exit_code": 2,
                "stderr": "Authorization: Bearer super_secret_token, error: missing target file"
            }),
        );

        // (ii) Already delivered into session_events on this branch (later rolled out of window).
        let rolled_ok = settle_native_task(
            &store,
            &head,
            first_step.step_id,
            "web.read",
            OperationOutcome::Succeeded,
            serde_json::json!({"text": "ok"}),
        );
        let rolled_fail = settle_native_task(
            &store,
            &head,
            first_step.step_id,
            "github.read",
            OperationOutcome::Failed,
            serde_json::json!({"status": "error", "text": "{\"exit_code\":1,\"stderr\":\"gh: Not Found (HTTP 404)\"}"}),
        );

        // (iii) Settled on this branch, but already disposed/consumed (no longer queued).
        let disposed_fail = settle_native_task(
            &store,
            &head,
            first_step.step_id,
            "bash",
            OperationOutcome::Failed,
            serde_json::json!({"exit_code": 1, "stderr": "already disposed"}),
        );

        // Write raw session_events for the rolled-out tool results and record a
        // terminal disposition for `disposed_fail.result_id` directly in SQLite.
        let _rolled_ok_ev = store
            .append_subject_raw_fact(
                &head,
                rolled_ok.result_id,
                "tool_result",
                &serde_json::json!({"v": 1, "text": "{\"ok\":true}", "call_id": rolled_ok.task_id.to_string()}),
            )
            .unwrap();
        let _rolled_fail_ev = store
            .append_subject_raw_fact(
                &head,
                rolled_fail.result_id,
                "tool_result",
                &serde_json::json!({"v": 1, "text": "{\"err\":true}", "call_id": rolled_fail.task_id.to_string()}),
            )
            .unwrap();
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO subject_event_dispositions(branch_id, event_id, step_id, disposition, commit_seq)
                 VALUES(?1, ?2, ?3, '\"handled\"', 99)",
                rusqlite::params![
                    branch.to_string(),
                    disposed_fail.result_id.to_string(),
                    first_step.step_id.to_string()
                ],
            )
            .unwrap();
        }

        let queued_ok_call = make_call(0, req, queued_ok.task_id, "context.notebook", CallStatus::Executed { ok: true });
        let queued_fail_call = make_call(0, req, queued_fail.task_id, "bash", CallStatus::Executed { ok: false });
        let rolled_ok_call = make_call(0, req, rolled_ok.task_id, "web.read", CallStatus::Executed { ok: true });
        let rolled_fail_call = make_call(0, req, rolled_fail.task_id, "github.read", CallStatus::Executed { ok: false });
        let disposed_fail_call = make_call(0, req, disposed_fail.task_id, "bash", CallStatus::Executed { ok: false });

        let call_items = [
            (queued_ok_call, 0usize),
            (queued_fail_call, 1),
            (rolled_ok_call, 2),
            (rolled_fail_call, 3),
            (disposed_fail_call, 4),
        ];
        let mut projection = Vec::new();
        for (mut item, idx) in call_items {
            item.at.seq = idx as u64;
            projection.push(Projected::Event(item));
        }
        // Ensure rolled tool_result seqs are strictly greater than every call's seq.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE session_events SET seq = 14 WHERE event_id = ?1",
                [rolled_ok.result_id.to_string()],
            )
            .unwrap();
            conn.execute(
                "UPDATE session_events SET seq = 15 WHERE event_id = ?1",
                [rolled_fail.result_id.to_string()],
            )
            .unwrap();
            // Verify O(1) indexed query plans for the lookup tables (no full table scans).
            for (sql, arg) in [
                ("SELECT data FROM task_results WHERE task_id=?1", queued_ok.task_id.to_string()),
                ("SELECT session_id, seq, event_type FROM session_events WHERE event_id=?1", rolled_ok.result_id.to_string()),
                ("SELECT raw_event_id FROM subject_raw_inputs WHERE source_event_id=?1 ORDER BY seq DESC LIMIT 8", rolled_ok.result_id.to_string()),
                ("SELECT agent_id, kind, source, consumed FROM inbox_events WHERE event_id=?1", queued_ok.result_id.to_string()),
            ] {
                let mut explain = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
                let plan: Vec<String> = explain
                    .query_map([arg], |row| row.get::<_, String>(3))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                assert!(
                    plan.iter().all(|line| !line.starts_with("SCAN ")),
                    "query must use an index, never full table scan ({sql}): {plan:?}"
                );
            }
        }
        // `NoFullScanHistory` panics if `call_items` is ever invoked, proving O(k) lookup.
        let history = NoFullScanHistory { leaf: 20 };

        let mut collected = NativeMessages::collect(
            &projection,
            &history,
            Some((&store, branch)),
            &HashSet::new(),
            true,
        )
        .expect("collect native messages with real store");

        // (i) Genuinely queued on active branch: promises next-turn delivery + redacted failure reason.
        let queued_ok_text = message_text(&collected.take(0).expect("queued ok")[0]);
        assert!(queued_ok_text.contains("结果正在排队送达"), "{queued_ok_text}");
        assert!(queued_ok_text.contains("等待下一轮送达"), "{queued_ok_text}");
        assert!(queued_ok_text.contains(&queued_ok.task_id.to_string()), "{queued_ok_text}");

        let queued_fail_text = message_text(&collected.take(1).expect("queued fail")[0]);
        assert!(queued_fail_text.contains("失败回执正在排队送达"), "{queued_fail_text}");
        assert!(queued_fail_text.contains("等待下一轮送达"), "{queued_fail_text}");
        assert!(queued_fail_text.contains("exit_code=2"), "{queued_fail_text}");
        assert!(queued_fail_text.contains("missing target file"), "{queued_fail_text}");
        assert!(!queued_fail_text.contains("super_secret_token"), "{queued_fail_text}");

        // (ii) Delivered earlier in branch history & rolled out of current window -> history.inspect.
        let rolled_ok_text = message_text(&collected.take(2).expect("rolled ok")[0]);
        assert!(rolled_ok_text.contains("正文已不在当前窗口"), "{rolled_ok_text}");
        assert!(rolled_ok_text.contains("history.inspect"), "{rolled_ok_text}");
        assert!(rolled_ok_text.contains(&format!("task_id={}", rolled_ok.task_id)), "{rolled_ok_text}");
        assert!(rolled_ok_text.contains("seq=14"), "{rolled_ok_text}");

        let rolled_fail_text = message_text(&collected.take(3).expect("rolled fail")[0]);
        assert!(rolled_fail_text.contains("详情已不在当前窗口"), "{rolled_fail_text}");
        assert!(rolled_fail_text.contains("history.inspect"), "{rolled_fail_text}");
        assert!(rolled_fail_text.contains("HTTP 404"), "{rolled_fail_text}");
        assert!(rolled_fail_text.contains("seq=15"), "{rolled_fail_text}");

        // (iii-a) Disposed on current branch -> SettledWithoutQueuedReceipt (no false promise).
        let disposed_fail_text = message_text(&collected.take(4).expect("disposed fail")[0]);
        assert!(disposed_fail_text.contains("不会再有后续待送达回执"), "{disposed_fail_text}");
        assert!(!disposed_fail_text.contains("等待下一轮送达"), "{disposed_fail_text}");

        // (iii-b) Real forked child branch: ancestor task settled on parent branch is NOT queued
        // on the child branch, while ancestor delivered history remains inspectable at seq=14.
        let child_branch = BranchId::new();
        let child_origin_ref = store
            .cas
            .seal_object(b"fork-origin", "text/plain", "test", "fork", 1)
            .unwrap()
            .object;
        let mut child_head = head.clone();
        child_head.branch_id = child_branch.clone();
        child_head.branch_origin = Some(child_origin_ref);
        let fork = shenko_store::SubjectBranchFork {
            schema_version: 1,
            agent_id: head.agent_id,
            branch_id: child_branch.clone(),
            parent_head: head.clone(),
            parent_snapshot_id: shenko_types::object::Digest::blake3(b"parent-snap"),
            parent_history_leaf: Some(20),
            parent_history_count: 2,
            parent_history_digest: shenko_types::object::Digest::blake3(b"parent-hist"),
            parent_note_revision: None,
            inherited_inputs: Vec::new(),
            root_task_id: EntityId::new(),
            first_step_id: EntityId::new(),
            created_commit: CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO),
            reason: "test-fork".into(),
        };
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO subject_branch_forks(branch_id, agent_id, parent_branch_id, data, created_commit_seq)
                 VALUES(?1, ?2, ?3, ?4, 100)",
                rusqlite::params![
                    child_branch.0.to_string(),
                    head.agent_id.to_string(),
                    head.branch_id.0.to_string(),
                    serde_json::to_string(&fork).unwrap()
                ],
            )
            .unwrap();
            conn.execute(
                "UPDATE subject_branch_heads SET branch_id = ?1, data = ?2 WHERE agent_id = ?3",
                rusqlite::params![
                    child_branch.0.to_string(),
                    serde_json::to_string(&child_head).unwrap(),
                    head.agent_id.to_string()
                ],
            )
            .unwrap();
        }
        let mut forked_collected = NativeMessages::collect(
            &projection[..3],
            &history,
            Some((&store, EntityId(child_branch.0))),
            &HashSet::new(),
            true,
        )
        .expect("collect on forked child branch");
        let forked_parent_task_text = message_text(&forked_collected.take(0).expect("forked ok")[0]);
        assert!(!forked_parent_task_text.contains("等待下一轮送达"), "{forked_parent_task_text}");
        assert!(forked_parent_task_text.contains("history.inspect"), "{forked_parent_task_text}");
        let forked_inherited_rolled = message_text(&forked_collected.take(2).expect("forked rolled")[0]);
        assert!(forked_inherited_rolled.contains("seq=14"), "{forked_inherited_rolled}");
        assert!(forked_inherited_rolled.contains("history.inspect"), "{forked_inherited_rolled}");

        // (iii-c) `receipt_context = None` must NEVER falsely promise next-turn delivery.
        let mut no_store_collected = NativeMessages::collect(
            &projection[..2],
            &history,
            None,
            &HashSet::new(),
            true,
        )
        .expect("collect without store");
        let no_store_ok = message_text(&no_store_collected.take(0).expect("no store ok")[0]);
        let no_store_fail = message_text(&no_store_collected.take(1).expect("no store fail")[0]);
        assert!(!no_store_ok.contains("等待下一轮送达"), "{no_store_ok}");
        assert!(!no_store_fail.contains("等待下一轮送达"), "{no_store_fail}");
    }
}
