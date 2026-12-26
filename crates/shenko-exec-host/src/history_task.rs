//! Read-only native history queries over the caller's committed raw session.
//! The session is derived from the subject task, never accepted as model input.
use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use shenko_store::{SessionEventFilter, Store, StoredSessionEvent};
use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation, ShellCommand};
use shenko_types::{
    commit::CommitRef,
    effect::{
        CheckpointContract, EffectContract, EffectContractBuilder, GuaranteeBasis,
        IdempotencyGuarantee, LifecycleContract, ResourceAccess,
    },
    evidence::{DecodeStatus, EvidenceReceipt},
    ids::*,
    object::*,
    operation::*,
    plugin_runtime::NativeCapabilityDeclaration,
    task::{ImplementationRef, TaskRecord},
};
use std::sync::Arc;

const CONTRACT: &[u8] = b"shenko.history.query/v1: own-subject raw session and retained obligation reads; no external effects; bounded previews and keyset obligation pages";
pub(crate) const MAX_QUERY_BYTES: usize = 4096;
const MAX_FILTER_VALUES: usize = 8;
const MAX_FILTER_VALUE_BYTES: usize = 64;
const MAX_LIMIT: usize = 50;
pub(crate) const MAX_PREVIEW_CHARS: usize = 400;
pub(crate) const MAX_NORMALIZED_BYTES: usize = 480 * 1024;

#[derive(schemars::JsonSchema, Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum HistoryOp {
    Search,
    List,
    Read,
    Obligations,
    ReadObligation,
}

#[derive(schemars::JsonSchema, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryInput {
    op: HistoryOp,
    obligation_id: Option<EntityId>,
    after: Option<shenko_store::subject_state::ObligationCursor>,
    query: Option<String>,
    event_id: Option<EntityId>,
    seq: Option<i64>,
    /// 历史事件 seq 起点（含），与账本 commit_ref.seq 独立。超过末条时返回最近窗口。
    #[serde(default)]
    from_seq: i64,
    to_seq: Option<i64>,
    #[schemars(range(min = 1, max = 50))]
    limit: Option<usize>,
    #[serde(default)]
    event_types: Vec<String>,
    #[serde(default)]
    roles: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum FrozenQuery {
    Search {
        query: String,
        filter: SessionEventFilter,
    },
    List {
        filter: SessionEventFilter,
    },
    ReadEvent {
        event_id: EntityId,
    },
    ReadSeq {
        seq: i64,
    },
    Obligations { agent_id: EntityId, after: Option<shenko_store::subject_state::ObligationCursor>, limit: usize },
    ReadObligation { agent_id: EntityId, obligation_id: EntityId },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FrozenInput {
    schema_version: u32,
    session_id: EntityId,
    query: FrozenQuery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head_commit_seq: Option<LedgerSeq>,
}

pub struct HistoryHandler {
    store: Arc<Store>,
}

impl HistoryHandler {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    fn plugin_id() -> EntityId {
        "8f0dc86b-19b4-46f7-a3a5-cb7235bdcf2a"
            .parse()
            .expect("fixed history plugin UUID")
    }

    fn seal_bytes(&self, bytes: &[u8], schema: &str) -> Result<ObjectRef> {
        match self.store.cas.seal_object(
            bytes,
            "application/json",
            "native-history-reads",
            schema,
            1,
        ) {
            Ok(sealed) => Ok(sealed.object),
            Err(error) => {
                self.store.close_external_writer();
                Err(error.into())
            }
        }
    }

    fn seal<T: Serialize>(&self, value: &T, schema: &str) -> Result<ObjectRef> {
        self.seal_bytes(&serde_json::to_vec(value)?, schema)
    }

    fn freeze(&self, value: serde_json::Value, session_id: EntityId, agent_id: EntityId) -> Result<FrozenInput> {
        let HistoryInput {
            op,
            obligation_id,
            after,
            query,
            event_id,
            seq,
            from_seq,
            to_seq,
            limit,
            mut event_types,
            mut roles,
        } = serde_json::from_value(value)?;
        ensure!(from_seq >= 0, "from_seq must be non-negative");
        if let Some(to_seq) = to_seq {
            ensure!(to_seq >= from_seq, "to_seq must be at least from_seq");
        }
        let limit_was_specified = limit.is_some();
        let limit = limit.unwrap_or(20);
        ensure!((1..=MAX_LIMIT).contains(&limit), "limit must be 1..=50");
        for values in [&event_types, &roles] {
            ensure!(values.len() <= MAX_FILTER_VALUES, "too many filter values");
            ensure!(
                values.iter().all(|value| {
                    !value.trim().is_empty() && value.len() <= MAX_FILTER_VALUE_BYTES
                }),
                "filter values must be non-empty and at most 64 bytes"
            );
        }
        event_types.sort();
        event_types.dedup();
        roles.sort();
        roles.dedup();
        let filter = SessionEventFilter {
            from_seq,
            to_seq: to_seq.unwrap_or(i64::MAX),
            limit,
            event_types,
            roles,
        };
        if !matches!(op, HistoryOp::Obligations | HistoryOp::ReadObligation) {
            ensure!(obligation_id.is_none() && after.is_none(), "raw history queries do not accept obligation coordinates");
        }
        let query = match op {
            HistoryOp::Obligations | HistoryOp::ReadObligation => {
                ensure!(query.is_none() && event_id.is_none() && seq.is_none() && from_seq == 0 && to_seq.is_none()
                    && filter.event_types.is_empty() && filter.roles.is_empty(),
                    "obligation reads do not accept raw history search filters");
                match op {
                    HistoryOp::Obligations => {
                        ensure!(obligation_id.is_none(), "obligations accepts after/limit; use read_obligation for one body");
                        FrozenQuery::Obligations { agent_id, after, limit }
                    }
                    HistoryOp::ReadObligation => {
                        ensure!(after.is_none() && !limit_was_specified, "read_obligation accepts only obligation_id");
                        FrozenQuery::ReadObligation { agent_id, obligation_id: obligation_id.context("read_obligation requires obligation_id")? }
                    }
                    _ => unreachable!(),
                }
            }
            HistoryOp::Search => {
                ensure!(
                    event_id.is_none() && seq.is_none(),
                    "search does not accept an event pointer"
                );
                let query = query.context("search requires query")?;
                let query = query.trim();
                ensure!(!query.is_empty(), "search query must not be empty");
                ensure!(
                    query.len() <= MAX_QUERY_BYTES,
                    "search query exceeds 4096 bytes"
                );
                FrozenQuery::Search {
                    query: query.into(),
                    filter,
                }
            }
            HistoryOp::List => {
                ensure!(
                    query.as_deref().is_none_or(str::is_empty)
                        && event_id.is_none()
                        && seq.is_none(),
                    "list accepts only range and filter fields"
                );
                FrozenQuery::List { filter }
            }
            HistoryOp::Read => {
                ensure!(
                    query.as_deref().is_none_or(str::is_empty)
                        && from_seq == 0
                        && to_seq.is_none()
                        && !limit_was_specified
                        && filter.event_types.is_empty()
                        && filter.roles.is_empty(),
                    "read accepts exactly one event_id or seq, without search filters"
                );
                match (event_id, seq) {
                    (Some(event_id), None) => FrozenQuery::ReadEvent { event_id },
                    (None, Some(seq)) => {
                        ensure!(seq >= 0, "seq must be non-negative");
                        FrozenQuery::ReadSeq { seq }
                    }
                    _ => anyhow::bail!("read requires exactly one of event_id or seq"),
                }
            }
        };
        Ok(FrozenInput {
            schema_version: 1,
            session_id,
            query,
            head_commit_seq: None,
        })
    }

    fn frozen(&self, operation: &OperationRecord) -> Result<FrozenInput> {
        let object = &operation.final_input_ref;
        let bytes = self.store.cas.read_object(&object.digest)?;
        ensure!(
            bytes.len() as u64 == object.bytes
                && Digest::blake3(&bytes) == object.digest
                && operation.input_digest == object.digest,
            "history_frozen_input_mismatch"
        );
        let frozen: FrozenInput = serde_json::from_slice(&bytes)?;
        ensure!(
            frozen.schema_version == 1,
            "unsupported_history_input_schema"
        );
        Ok(frozen)
    }

    fn operation_parts(
        &self,
        invocation: &NativeTaskInvocation,
        session_id: EntityId,
        input_ref: ObjectRef,
    ) -> Result<(OperationRecord, AttemptRecord)> {
        let bindings = ResourceBindings {
            provider: "store.session_events.v1".into(),
            account_identity: String::new(),
            runtime_node: invocation.task_invocation.node_id.to_string(),
            mount_generation: 0,
            capability_level: "read_only_own_subject_history".into(),
            extra: serde_json::json!({"session_id": session_id, "agent_id": invocation.task.agent_id}),
        };
        let resource = self.seal(&bindings, "history-query-binding")?;
        let acceptance = self.seal(
            &"a bounded chronological read of immutable raw rows, or an explicit read failure",
            "history-query-acceptance",
        )?;
        let retry = self.seal(
            &"re-read only the frozen immutable range under the original armed attempt; never arm again",
            "history-query-retry",
        )?;
        let contract_digest = Digest::blake3(CONTRACT);
        let version = VersionRef {
            artifact: ArtifactRef {
                digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                locator: "builtin:history-query-v1".into(),
            },
            symbol: "history.query.execute".into(),
            schema: SchemaRef {
                name: "history-query-observation-v1".into(),
                major: 1,
                digest: shenko_kernel::native_artifact::native_schema_digest("history-query-observation-v1", 1),
            },
        };
        let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
        let operation = OperationRecord {
            record_schema_version: 1,
            operation_id: invocation.operation_id,
            record_revision: RecordRevision(0),
            task_id: invocation.task_invocation.task_id,
            logical_key: "native-handler".into(),
            operation_name: "history.query.v1".into(),
            input_schema_version: 1,
            output_schema_version: 1,
            input_digest: input_ref.digest.clone(),
            final_input_ref: input_ref,
            contract_ref: OperationContractRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                contract_digest,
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
            effect_status: EffectStatus::None,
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
        Ok((operation, attempt))
    }

    fn query(&self, frozen: &FrozenInput) -> Result<(serde_json::Value, OperationOutcome)> {
        match &frozen.query {
            FrozenQuery::Obligations { agent_id, after, limit } => {
                let page = self.store.subject_obligations_page(*agent_id, after.as_ref(), *limit)?;
                // A page is a bounded directory; complete retained bodies
                // have their exact read operation. Long commitments cannot
                // make the default listing exceed native result delivery.
                let summaries: Vec<_> = page.obligations.iter().map(|body| {
                    let description: String = body.description.chars().take(200).collect();
                    let resume: String = body.resume_condition.chars().take(100).collect();
                    serde_json::json!({"obligation_id":body.obligation_id,
                        "description_preview":description,"resume_condition_preview":resume,
                        "truncated": description != body.description || resume != body.resume_condition,
                        "due_at":body.due_at,"depends_on_task_id":body.depends_on_task_id})
                }).collect();
                Ok((serde_json::json!({"schema_version":1,"status":"ok","op":"obligations",
                    "page":{"total_open":page.total_open,"obligations":summaries,"next":page.next}}), OperationOutcome::Succeeded))
            }
            FrozenQuery::ReadObligation { agent_id, obligation_id } => {
                let body = self.store.subject_obligation(*agent_id, *obligation_id)?;
                match body {
                    Some((obligation, state)) => Ok((serde_json::json!({"schema_version":1,"status":"ok","op":"read_obligation",
                        "obligation_id":obligation_id,"obligation":obligation,"state":state}), OperationOutcome::Succeeded)),
                    None => Ok((serde_json::json!({"schema_version":1,"status":"not_found","op":"read_obligation",
                        "obligation_id":obligation_id}), OperationOutcome::Failed)),
                }
            }
            FrozenQuery::Search { filter, .. } | FrozenQuery::List { filter } => {
                let head = self.store.branch_history_leaf_seq(frozen.session_id)?.unwrap_or(0);
                let mut effective = filter.clone();
                if filter.from_seq > head {
                    effective.from_seq = (head - filter.limit as i64 + 1).max(0);
                    effective.to_seq = head;
                }
                let mut result = if let FrozenQuery::Search { query, .. } = &frozen.query {
                    let events = self.store.search_branch_history(frozen.session_id, query, &effective)?;
                    collection_result("search", frozen.session_id, &effective, events, Some(query))
                } else {
                    let events = self.store.list_branch_history(frozen.session_id, &effective)?;
                    collection_result("list", frozen.session_id, &effective, events, None)
                };
                if filter.from_seq > head {
                    result["effective_from_seq"] = effective.from_seq.into();
                    result["head_seq"] = head.into();
                    result["head_commit_seq"] = serde_json::to_value(frozen.head_commit_seq)?;
                    result["note"] = format!("from_seq {} 超过末条历史事件 seq {head}，已从事件 seq {} 查询最近窗口。commit_ref.seq 是主体账本提交序号，不能用作历史事件序号。", filter.from_seq, effective.from_seq).into();
                }
                Ok((result, OperationOutcome::Succeeded))
            }
            FrozenQuery::ReadEvent { event_id } => {
                let event = self.store.branch_history_event(frozen.session_id, *event_id)?;
                Ok(read_result(frozen.session_id, *event_id, None, event, None))
            }
            FrozenQuery::ReadSeq { seq } => {
                let event = self
                    .store
                    .branch_history_range(frozen.session_id, *seq, *seq)?
                    .into_iter()
                    .next();
                let last_seq = event
                    .is_none()
                    .then(|| self.store.branch_history_leaf_seq(frozen.session_id))
                    .transpose()?
                    .flatten();
                Ok(read_result(
                    frozen.session_id,
                    EntityId::nil(),
                    Some(*seq),
                    event,
                    last_seq,
                ))
            }
        }
    }

    fn observe(
        &self,
        operation: &OperationRecord,
        attempt: &AttemptRecord,
        frozen: &FrozenInput,
    ) -> Result<OperationRecord> {
        let (result, mut outcome) = self.query(frozen)?;
        let bytes = serde_json::to_vec(&result)?;
        let raw = self.seal_bytes(&bytes, "history-query-observation")?;
        let normalized = if bytes.len() <= MAX_NORMALIZED_BYTES {
            raw.clone()
        } else {
            outcome = OperationOutcome::Failed;
            self.seal(
                &serde_json::json!({
                    "schema_version": 1,
                    "status": "failed",
                    "session_id": frozen.session_id,
                    "error": {
                        "code": "normalized_result_too_large",
                        "message": "the exact observation is sealed in raw evidence; increase the bounded native result contract before delivery"
                    }
                }),
                "history-query-result",
            )?
        };
        let evidence = EvidenceReceipt {
            record_schema_version: 1,
            receipt_id: EntityId::new(),
            operation_id: Some(operation.operation_id),
            attempt_id: Some(attempt.attempt_id),
            source_id: "history.query.v1".into(),
            source_instance_id: attempt.node_id.to_string(),
            source_event_key: Some(format!("raw-history:{}", attempt.attempt_id)),
            producer_epoch: Some(attempt.epoch.0),
            producer_schema_version: Some("1".into()),
            raw_ref: raw,
            decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
            decode_status: DecodeStatus::Decoded,
            observation_level: None,
            normalized_ref: Some(normalized),
            observed_at: Some(chrono::Utc::now()),
            received_commit: operation.prepared_commit,
        };
        self.store.record_external_evidence(
            operation.operation_id,
            attempt.attempt_id,
            evidence,
            Some(outcome),
            EffectStatus::None,
        )
    }

    async fn run(&self, mut invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        ensure!(
            invocation.task.kind == "history.query" && invocation.task.definition_version == 1,
            "history_task_identity_mismatch"
        );
        let (head, _) = self.store.load_subject(invocation.task.agent_id)?;
        let step_id = invocation
            .task
            .created_by_step_id
            .context("history_task_has_no_subject_step")?;
        self.store
            .get_step(&head.branch_id, step_id)?
            .context("history_task_origin_is_outside_current_subject_branch")?;
        let mut frozen = self.freeze(
            std::mem::take(&mut invocation.input), EntityId(head.branch_id.0), head.agent_id,
        ).map_err(shenko_kernel::task::NativeInputError::invalid)?;
        frozen.head_commit_seq = Some(head.committed_at.seq);
        let input_ref = self.seal(&frozen, "history-query-frozen-input")?;
        let (mut operation, mut attempt) =
            self.operation_parts(&invocation, frozen.session_id, input_ref)?;
        if let Some(existing) = self.store.arm_external_operation(
            &invocation.task_invocation,
            &mut operation,
            &mut attempt,
        )? {
            return Ok(existing);
        }
        self.observe(&operation, &attempt, &frozen)
    }
}

#[async_trait]
impl NativeTaskHandler for HistoryHandler {
    fn input_schema(&self) -> serde_json::Value {
        shenko_types::tool::parameters_for::<HistoryInput>()
    }

    fn shell_command(&self) -> Option<ShellCommand> {
        Some(ShellCommand {
            name: "history".into(),
            positional: vec!["op".into(), "query".into()],
        })
    }

    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: "history.query".into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "native-history-reader/1".into(),
            authority_refs: vec!["store.session_events.read.own_subject/v1".into(), "store.subject_obligations.read.own_subject/v1".into()],
            prompt_section: Some(
                "history.query/v1 是已安装的只读原始历史 child。搜索：{\"op\":\"search\",\"query\":\"深刻\",\"from_seq\":0,\"limit\":20}；列事件用 op=list；按搜索结果重读用 op=read 且只给一个 event_id 或 seq。可选 event_types/roles 数组过滤。结果按 seq 升序，经后续真实 task_result 返回；search/list 只有有界 data_preview，search 尽量展示匹配位置，截断标志和起始位置说明预览并非全文；起点是原始 data 的 Unicode 标量位置，不是字节或 UTF-16 偏移。预览没显示某内容不证明原文没有；需要完整正文时使用 read。义务全集分页：{\"op\":\"obligations\",\"limit\":20}，每项为有界preview，按返回page.next原样作为after继续；全文与当前状态：{\"op\":\"read_obligation\",\"obligation_id\":\"...\"}，返回的结构化义务引用会进入下一轮工作前沿。分页是实时读取，期间完成的旧项不会导致keyset漏项。不得把尚未返回的回忆当成已核实事实。"
                    .into(),
            ),
        })
    }

    /// effect contract of `history.query.v1`.
    ///
    /// The definition only reads the caller's own committed raw session and obligations. It
    /// has no external effect, so none of the five actions applies: a read is
    /// not reset, restored, replayed, cancelled or compensated. The
    /// declaration says exactly that instead of borrowing another
    /// operation's guarantee.
    fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
        let descriptor = self.descriptor()?;
        Ok(vec![EffectContractBuilder::new(
            descriptor.implementation_ref.plugin_id,
            descriptor.implementation(),
            "history.query.v1",
            descriptor.definition_version,
        )
        .resource("store_raw_session", "own_subject", ResourceAccess::Read)
        .resource("store_subject_obligations", "own_subject", ResourceAccess::Read)
        .idempotency(IdempotencyGuarantee::BestEffort)
        .checkpoint(CheckpointContract {
            capturable: Vec::new(),
            excluded: vec!["committed session events".into(), "retained obligations".into()],
            coordinated: false,
            consistency: "none".into(),
        })
        .lifecycle(LifecycleContract {
            on_upgrade: "an in-flight read is not repeated; its result stays queryable".into(),
            on_uninstall: "the definition is withdrawn; committed history stays readable".into(),
            on_crash: "a read has no effect to reconcile; the attempt stays queryable".into(),
            receipt_readable_after_removal: true,
        })
        .basis(GuaranteeBasis::ClaimOnly)
        .build()])
    }

    /// The capability this definition offers while it is installed.
    fn capabilities(&self) -> Vec<NativeCapabilityDeclaration> {
        vec![NativeCapabilityDeclaration {
            capability_id: "native.history.query".into(),
            version: "1".into(),
            description: "Search/list/read own raw history and page/read retained obligations, with bounded projections".into(),
            usage: Some("delegate:history.query:1 {\"op\":\"search\",\"query\":\"...\",\"from_seq\":0,\"limit\":20}".into()),
        }]
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        self.run(invocation).await
    }

    async fn reconcile(
        &self,
        task: &TaskRecord,
        operation_id: EntityId,
    ) -> Result<OperationRecord> {
        let operation = self.store.external_operation(operation_id)?;
        ensure!(
            operation.task_id == task.task_id && operation.operation_name == "history.query.v1",
            "original_operation_contract_mismatch"
        );
        if operation.state == OperationState::Resolved {
            return Ok(operation);
        }
        let attempt = self.store.external_operation_attempt(operation_id)?;
        if operation.state != OperationState::InFlight
            || attempt.dispatch_stage != AttemptDispatchStage::Armed
        {
            // Existing unknown/conflict evidence is authoritative. A later
            // successful read must not erase it or create another attempt.
            return Ok(operation);
        }
        let frozen = self.frozen(&operation)?;
        self.observe(&operation, &attempt, &frozen)
    }
}

pub(crate) fn event_ref(event: &StoredSessionEvent) -> String {
    format!(
        "session:{}/event:{}/seq:{}",
        event.session_id, event.event_id, event.seq
    )
}

// FTS/LIKE can match ASCII case-insensitively. KMP keeps this linear even for
// long repeated inputs; the bounded prefix table never allocates on the heap.
pub(crate) fn ascii_match_offset(text: &str, query: &str) -> Option<usize> {
    let pattern = query.as_bytes();
    if pattern.is_empty() || pattern.len() > MAX_QUERY_BYTES || !query.is_ascii() {
        return None;
    }
    let mut prefix = [0_u16; MAX_QUERY_BYTES];
    for i in 1..pattern.len() {
        let mut matched = usize::from(prefix[i - 1]);
        while matched > 0 && !pattern[i].eq_ignore_ascii_case(&pattern[matched]) {
            matched = usize::from(prefix[matched - 1]);
        }
        if pattern[i].eq_ignore_ascii_case(&pattern[matched]) {
            matched += 1;
        }
        prefix[i] = matched as u16; // at most MAX_QUERY_BYTES - 1
    }
    let mut matched = 0;
    for (index, byte) in text.bytes().enumerate() {
        while matched > 0 && !byte.eq_ignore_ascii_case(&pattern[matched]) {
            matched = usize::from(prefix[matched - 1]);
        }
        if byte.eq_ignore_ascii_case(&pattern[matched]) {
            matched += 1;
        }
        if matched == pattern.len() {
            return Some(index + 1 - pattern.len());
        }
    }
    None
}

pub(crate) fn event_summary(event: &StoredSessionEvent, query: Option<&str>) -> serde_json::Value {
    // The store can return FTS matches without a byte-identical substring.
    // Center only a literal (or ASCII case-insensitive) match we can locate;
    // otherwise retain the prefix and explicitly report that no match is shown.
    let matched_byte = query.filter(|query| !query.is_empty()).and_then(|query| {
        event.data.find(query).or_else(|| ascii_match_offset(&event.data, query))
    });
    let matched_char = matched_byte.map(|offset| event.data[..offset].chars().count());
    let query_chars = query.map_or(0, |query| query.chars().count());
    let left_context = MAX_PREVIEW_CHARS.saturating_sub(query_chars).min(100);
    let start = matched_char.map_or(0, |offset| offset.saturating_sub(left_context));
    let mut chars = event.data.chars().skip(start);
    let preview: String = chars.by_ref().take(MAX_PREVIEW_CHARS).collect();
    let truncated_before = start > 0;
    let truncated_after = chars.next().is_some();
    let match_visible = matched_char.is_some_and(|offset| {
        offset - start + query_chars <= preview.chars().count()
    });
    serde_json::json!({
        "event_ref": event_ref(event),
        "event_id": event.event_id,
        "session_id": event.session_id,
        "seq": event.seq,
        "event_type": event.event_type,
        "role": event.role,
        "data_preview": preview,
        "data_preview_start_char": start,
        "data_preview_truncated": truncated_before || truncated_after,
        "data_preview_truncated_before": truncated_before,
        "data_preview_truncated_after": truncated_after,
        "data_preview_match_visible": match_visible,
    })
}

pub(crate) fn collection_result(
    op: &str,
    session_id: EntityId,
    filter: &SessionEventFilter,
    events: Vec<StoredSessionEvent>,
    query: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "status": "ok",
        "op": op,
        "session_id": session_id,
        "range": {"from_seq": filter.from_seq, "to_seq": filter.to_seq},
        "events": events.iter().map(|event| event_summary(event, query)).collect::<Vec<_>>(),
    })
}

pub(crate) fn read_result(
    session_id: EntityId,
    event_id: EntityId,
    seq: Option<i64>,
    event: Option<StoredSessionEvent>,
    last_seq: Option<i64>,
) -> (serde_json::Value, OperationOutcome) {
    let Some(event) = event else {
        let message = match (seq, last_seq) {
            (Some(requested), Some(last)) if requested > last => format!(
                "no event with seq {requested} in this subject's raw session (valid history seq range is 0..={last}; commit_ref seq counts commits, not history events)"
            ),
            _ => "no such event in this subject's raw session".to_owned(),
        };
        return (
            serde_json::json!({
                "schema_version": 1,
                "status": "failed",
                "op": "read",
                "session_id": session_id,
                "requested": {"event_id": (event_id != EntityId::nil()).then_some(event_id), "seq": seq},
                "error": {"code": "event_not_found", "message": message}
            }),
            OperationOutcome::Failed,
        );
    };
    (
        serde_json::json!({
            "schema_version": 1,
            "status": "ok",
            "op": "read",
            "event": {
                "event_ref": event_ref(&event),
                "event_id": event.event_id,
                "session_id": event.session_id,
                "seq": event.seq,
                "event_type": event.event_type,
                "role": event.role,
                "data": event.data,
            }
        }),
        OperationOutcome::Succeeded,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_types::task::TaskInvocation;
    use shenko_types::agent::CallContext;
    use shenko_types::store::{RawSession, RawSessionEvent, WriteBatch};
    use shenko_types::task::{DispatchEligibility, RunMode, TaskOwner, TaskState};

    #[test]
    fn search_preview_exposes_late_match_and_preserves_raw_read() {
        let dir = std::env::temp_dir().join(format!("shenko-history-preview-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap());
        let handler = HistoryHandler::new(store.clone());
        let (session_id, agent_id) = (EntityId::new(), EntityId::new());
        let data = serde_json::json!({"text": format!("{}青铜仪器编号 P6O0-l1I-283{}", "前".repeat(600), "后".repeat(500))}).to_string();
        let ascii = serde_json::json!({"text": format!("{} NEEdLe {}", "before ".repeat(100), "after ".repeat(100))}).to_string();
        let normalized = serde_json::json!({"text": format!("{} Café {}", "before ".repeat(100), "after ".repeat(100))}).to_string();
        let long_match = serde_json::json!({"text": format!("{} {} {}", "before ".repeat(100), "A".repeat(600), "after ".repeat(100))}).to_string();
        let mut batch = WriteBatch::new();
        batch.raw_session_upserts.push(RawSession {
            session_id, agent_id, started_at: "2026-10-26T00:00:00Z".into(), data: "{}".into(),
        });
        for (seq, body) in [(1, data.clone()), (2, ascii), (3, normalized), (4, long_match)] {
            batch.session_event_upserts.push(RawSessionEvent {
                event_id: EntityId::new(), session_id, seq, event_type: "user".into(), role: "user".into(), data: body,
            });
        }
        store.commit(batch).unwrap();
        let query = |input| handler.query(&handler.freeze(input, session_id, agent_id).unwrap()).unwrap().0;
        let found = query(serde_json::json!({"op":"search", "query":"青铜仪器"}));
        let event = &found["events"][0];
        let preview = event["data_preview"].as_str().unwrap();
        let start = event["data_preview_start_char"].as_u64().unwrap() as usize;
        assert_eq!(event["seq"], 1);
        assert!(preview.contains("青铜仪器编号 P6O0-l1I-283"));
        assert!(preview.chars().count() <= MAX_PREVIEW_CHARS);
        assert_eq!(preview, data.chars().skip(start).take(MAX_PREVIEW_CHARS).collect::<String>());
        assert_eq!(event["data_preview_match_visible"], true);
        assert_eq!(event["data_preview_truncated_before"], true);
        assert_eq!(event["data_preview_truncated_after"], true);

        let list = query(serde_json::json!({"op":"list", "limit":1}));
        assert_eq!(list["events"][0]["data_preview_start_char"], 0);
        assert!(!list["events"][0]["data_preview"].as_str().unwrap().contains("青铜仪器"));
        let read = query(serde_json::json!({"op":"read", "seq":1}));
        assert_eq!(read["event"]["data"], data);

        let ascii_match = query(serde_json::json!({"op":"search", "query":"needle"}));
        assert!(ascii_match["events"][0]["data_preview"].as_str().unwrap().contains("NEEdLe"));
        assert_eq!(ascii_match["events"][0]["data_preview_match_visible"], true);
        // FTS can match after accent normalization without any literal span.
        let folded = query(serde_json::json!({"op":"search", "query":"cafe"}));
        assert_eq!(folded["events"][0]["data_preview_match_visible"], false);
        assert_eq!(folded["events"][0]["data_preview_start_char"], 0);
        let long = query(serde_json::json!({"op":"search", "query":"a".repeat(600)}));
        assert_eq!(long["events"][0]["seq"], 4);
        assert_eq!(long["events"][0]["data_preview_match_visible"], false);
        assert_eq!(long["events"][0]["data_preview"].as_str().unwrap().chars().count(), MAX_PREVIEW_CHARS);
        let mut frozen = handler.freeze(serde_json::json!({"op":"search", "query":"needle", "from_seq":2_493_700}), session_id, agent_id).unwrap();
        frozen.head_commit_seq = Some(LedgerSeq(2_493_700));
        let corrected = handler.query(&frozen).unwrap().0;
        assert_eq!(corrected["head_seq"], 4);
        assert_eq!(corrected["head_commit_seq"], 2_493_700);
        assert_eq!(corrected["effective_from_seq"], 0);
        assert_eq!(corrected["events"][0]["seq"], 2);
        let recent = query(serde_json::json!({"op":"list","from_seq":500,"limit":2}));
        assert_eq!(recent["effective_from_seq"], 3);
        assert_eq!(recent["events"][0]["seq"], 3);
        let exact = query(serde_json::json!({"op":"list","from_seq":4}));
        assert_eq!(exact["events"][0]["seq"], 4);
        assert!(exact.get("note").is_none());
        let list_empty_query = query(serde_json::json!({"op":"list", "query":"", "limit":1}));
        assert_eq!(list_empty_query["events"][0]["seq"], 1);
        let missing_seq = query(serde_json::json!({"op":"read", "seq":999}));
        assert_eq!(missing_seq["error"]["code"], "event_not_found");
        assert!(missing_seq["error"]["message"].as_str().unwrap().contains("0..=4"));
        let obligations = query(serde_json::json!({"op":"obligations","limit":1}));
        assert_eq!(obligations["page"]["total_open"], 0);
        assert_eq!(obligations["page"]["obligations"], serde_json::json!([]));
        let obligation_id = EntityId::new();
        let obligation = query(serde_json::json!({"op":"read_obligation","obligation_id":obligation_id}));
        assert_eq!(obligation["status"], "not_found");
        assert_eq!(obligation["obligation_id"], serde_json::to_value(obligation_id).unwrap());
        drop(handler);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn armed_history_query_recovers_on_original_attempt_without_duplicate_evidence() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-history-recovery-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let (db, cas) = (dir.join("shenko.db"), dir.join("cas"));
        let (session_id, agent_id, event_id) = (EntityId::new(), EntityId::new(), EntityId::new());
        let store = Arc::new(Store::open(db.clone(), cas.clone()).unwrap());
        let handler = HistoryHandler::new(store.clone());
        let frozen = handler
            .freeze(
                serde_json::json!({"op":"search","query":"深刻"}),
                session_id, agent_id,
            )
            .unwrap();
        let input_ref = handler.seal(&frozen, "history-query-frozen-input").unwrap();
        let (task_id, operation_id, invocation_id) =
            (EntityId::new(), EntityId::new(), EntityId::new());
        let epoch = ControllerEpoch(1);
        let zero = CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO);
        let task = TaskRecord {
            record_schema_version: 1,
            task_id,
            task_revision: TaskRevision(0),
            record_revision: RecordRevision(0),
            agent_id,
            conversation_id: agent_id,
            owner: TaskOwner::Task {
                id: EntityId::new(),
            },
            background: false,
            kind: "history.query".into(),
            definition_version: 1,
            implementation_ref: handler.descriptor()?.implementation_ref,
            input_ref: input_ref.clone(),
            state: TaskState::Running {
                checkpoint_ref: None,
                invocation_id,
                mode: RunMode::Run,
                epoch,
            },
            abort_request: None,
            memos: serde_json::Map::new(),
            residual_case_ids: vec![],
            created_by_step_id: None,
            dispatch_eligibility: DispatchEligibility::Ready,
            no_progress_crashes: 0,
            first_run_at: None,
            terminal_at: None,
            created_commit: zero,
            updated_commit: zero,
        };
        let mut batch = WriteBatch::new();
        batch.raw_session_upserts.push(RawSession {
            session_id,
            agent_id,
            started_at: "2026-10-26T00:00:00Z".into(),
            data: "{}".into(),
        });
        batch.session_event_upserts.push(RawSessionEvent {
            event_id,
            session_id,
            seq: 1,
            event_type: "user".into(),
            role: "user".into(),
            data: serde_json::json!({"v":1,"text":"深刻原文"}).to_string(),
        });
        batch.task_upserts.push(task.clone());
        store.commit(batch).unwrap();
        let task_invocation = TaskInvocation {
            task_id,
            task_revision: TaskRevision(0),
            record_revision: RecordRevision(0),
            invocation_id,
            epoch,
            software_generation: RuntimeGeneration::default(),
            worker_id: EntityId::new(),
            node_id: EntityId::new(),
        };
        let mut context = CallContext::new_system(RuntimeGeneration::default());
        context.task_id = Some(task_id);
        context.invocation_id = Some(invocation_id);
        context.controller_epoch = epoch;
        let invocation = NativeTaskInvocation {
            context,
            task_invocation: task_invocation.clone(),
            task,
            operation_id,
            authority: AuthorityRef {
                delegation_id: task_id,
                delegation_revision: RecordRevision(0),
                decision_ref: EntityId::new(),
            },
            input: serde_json::Value::Null,
            child_tools: None,
            cancellation: Default::default(),
        };
        let (mut operation, mut attempt) = handler
            .operation_parts(&invocation, session_id, input_ref)
            .unwrap();
        assert!(
            store
                .arm_external_operation(&task_invocation, &mut operation, &mut attempt)
                .unwrap()
                .is_none()
        );
        let attempt_id = attempt.attempt_id;
        assert_eq!(operation.state, OperationState::InFlight);
        assert!(
            store
                .external_operation_evidence(operation_id)
                .unwrap()
                .is_empty()
        );

        // Deterministic crash point: T1 is durable, no observation/E1 exists.
        drop(handler);
        drop(store);
        let reopened = Arc::new(Store::open(db, cas).unwrap());
        let recovered = HistoryHandler::new(reopened.clone());
        let task = reopened.external_task(task_id).unwrap();
        let resolved = recovered.reconcile(&task, operation_id).await.unwrap();
        assert_eq!(resolved.state, OperationState::Resolved);
        assert_eq!(resolved.outcome, Some(OperationOutcome::Succeeded));
        assert_eq!(resolved.effect_status, EffectStatus::None);
        assert_eq!(
            reopened
                .external_operation_attempts(operation_id)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            reopened
                .external_operation_attempt(operation_id)
                .unwrap()
                .attempt_id,
            attempt_id
        );
        let evidence = reopened.external_operation_evidence(operation_id).unwrap();
        assert_eq!(evidence.len(), 1);
        for id in [operation_id, evidence[0].receipt_id] {
            assert_eq!(reopened.subject_observation_refs(agent_id, id, false)?, vec![evidence[0].raw_ref.clone()]);
            assert!(reopened.subject_observation_refs(EntityId::new(), id, false)?.is_empty());
        }
        assert_eq!(reopened.subject_observation_refs(agent_id, operation_id, true)?, vec![evidence[0].raw_ref.clone()]);
        assert!(reopened.subject_observation_refs(agent_id, evidence[0].receipt_id, true)?.is_empty());
        let normalized = evidence[0].normalized_ref.as_ref().unwrap();
        let result: serde_json::Value =
            serde_json::from_slice(&reopened.cas.read_object(&normalized.digest).unwrap()).unwrap();
        assert_eq!(
            result
                .pointer("/events/0/event_id")
                .and_then(serde_json::Value::as_str),
            Some(&*event_id.to_string())
        );
        assert!(
            result
                .pointer("/events/0/data_preview")
                .and_then(serde_json::Value::as_str)
                .unwrap()
                .contains("深刻原文")
        );

        // Settlement replay reuses E1 instead of adding another observation.
        let settled = recovered.reconcile(&task, operation_id).await.unwrap();
        assert_eq!(settled.state, OperationState::Resolved);
        assert_eq!(
            reopened
                .external_operation_attempts(operation_id)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            reopened
                .external_operation_evidence(operation_id)
                .unwrap()
                .len(),
            1
        );
        // 让下游处理器直接使用恢复出的 E1。检查实际封存的目标和摘要。
        let next = |handler: &dyn NativeTaskHandler, input: serde_json::Value| -> Result<NativeTaskInvocation> {
            let descriptor = handler.descriptor()?;
            let mut call = invocation.clone();
            let id = EntityId::new();
            let run = EntityId::new();
            call.task.task_id = id;
            call.task.kind = descriptor.kind;
            call.task.implementation_ref = descriptor.implementation_ref;
            call.task.input_ref = recovered.seal(&input, "fixture-input")?;
            call.task.state = TaskState::Running { checkpoint_ref: None, invocation_id: run, mode: RunMode::Run, epoch };
            call.context.task_id = Some(id);
            call.context.invocation_id = Some(run);
            call.task_invocation.task_id = id;
            call.task_invocation.invocation_id = run;
            call.operation_id = EntityId::new();
            call.authority.delegation_id = id;
            call.input = input;
            let mut batch = WriteBatch::new();
            batch.task_upserts.push(call.task.clone());
            reopened.commit(batch)?;
            Ok(call)
        };
        let retention = crate::RetentionApplyHandler::new(reopened.clone());
        let request = next(&retention, serde_json::json!({"request_id":EntityId::new(), "mechanism":"status",
            "target_refs":[operation_id,evidence[0].receipt_id], "reason":"查询观察对象"}))?;
        let status = retention.execute(request).await?;
        assert_eq!(status.outcome, Some(OperationOutcome::Succeeded));
        let targets: serde_json::Value = serde_json::from_slice(&reopened.cas.read_object(&status.final_input_ref.digest)?)?;
        assert_eq!(targets["target_refs"], serde_json::json!([evidence[0].raw_ref, evidence[0].raw_ref]));
        let node = Arc::new(parking_lot::Mutex::new(shenko_node::Node::open(&dir.join("node"))?));
        let catalog = Arc::new(shenko_awareness_core::CognitionCatalog::new(node));
        let writer = crate::CognitionWriteHandler::new(reopened.clone(), catalog, dir.join("packages"), None);
        let request = next(&writer, serde_json::json!({"unit_id":"awareness.source", "revision":"0.1.0",
            "kind":"awareness", "title":"观察来源", "capability_card":"观察", "body":"记录已观察到的历史事件。",
            "derived_from":{"kind":"cas_object", "reference":format!("operation:{operation_id}")}}))?;
        let write = writer.execute(request).await?;
        let unit: serde_json::Value = serde_json::from_slice(&reopened.cas.read_object(&write.final_input_ref.digest)?)?;
        assert_eq!(unit["derived_from"]["digest"], serde_json::json!(evidence[0].raw_ref.digest));
        drop(writer);
        drop(retention);
        drop(recovered);
        drop(reopened);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn query_tool_schemas_enforce_limit_bounds_without_silent_clamping() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-limit-schema-{}", EntityId::new()));
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
        let history = HistoryHandler::new(Arc::clone(&store));
        let memory = crate::memory_task::MemoryHandler::new(Arc::clone(&store));
        let errors = crate::runtime_error::ErrorsReadHandler::new(Arc::clone(&store));

        for (name, schema, sample_op) in [
            ("history.query", history.input_schema(), "list"),
            ("memory.query", memory.input_schema(), "search"),
            ("errors.read", errors.input_schema(), "list"),
        ] {
            let limit_prop = schema
                .pointer("/properties/limit")
                .expect("limit property in schema");
            assert_eq!(limit_prop["minimum"], serde_json::json!(1), "{name} schema: {schema}");
            assert_eq!(limit_prop["maximum"], serde_json::json!(50), "{name} schema: {schema}");

            let offered = shenko_types::tool::OfferedTool {
                name: name.into(),
                description: name.into(),
                parameters: schema,
                executor: shenko_types::tool::ToolExecutor::Subject {
                    artifact: Digest::blake3(name.as_bytes()),
                },
            };
            assert!(
                offered
                    .arguments(&serde_json::json!({"op": sample_op, "limit": 60}).to_string())
                    .is_err(),
                "{name} must reject limit=60 via schema validation"
            );
            assert!(
                offered
                    .arguments(&serde_json::json!({"op": sample_op, "limit": 0}).to_string())
                    .is_err(),
                "{name} must reject limit=0 via schema validation"
            );
            assert!(
                offered
                    .arguments(&serde_json::json!({"op": sample_op, "limit": 50}).to_string())
                    .is_ok(),
                "{name} must accept limit=50"
            );
        }
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }
}
