//! 在临时 Store 中重建已结算的合成原生往返，不调用外部插件或写入真实工作区。
use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::json;
use shenko_store::{Store, StoredSessionEvent};
use shenko_types::{
    ids::{EntityId, RecordRevision},
    inbox::{InboxEvent, InboxEventKind},
    object::{ArtifactRef, VersionRef},
    operation::{
        AuthorityRef, EffectStatus, OperationContractRef, OperationOutcome, OperationRecord,
        OperationState,
    },
    output::ProviderToolCall,
    store::WriteBatch,
    subject::SubjectBranchHead,
    task::{TaskOutcome, TaskRecord, TaskResult, TaskState},
    tool::provider_tool_name,
};

pub fn past_read(
    store: &Store,
    db: &std::path::Path,
    head: &SubjectBranchHead,
    kind: &str,
    text: &str,
) -> Result<StoredSessionEvent> {
    let agent = head.agent_id;
    let request = EntityId::new();
    let step = head.next_step_id;
    let call = ProviderToolCall {
        id: "call-7".into(),
        name: provider_tool_name("task", kind, 7),
        arguments: json!({"path":"archive.txt"}).to_string(),
    };
    let id = call.action_id(request);
    let exchange = json!({"step_id":step,"request_id":request,"action_id":id});
    let op = EntityId::new();
    let result_id = EntityId::new();
    let observation = json!({"status":"ok","text":text});
    let seal = |value: &serde_json::Value| {
        store
            .cas
            .seal_object(
                value.to_string().as_bytes(),
                "application/json",
                "fixture",
                "json",
                1,
            )
            .map(|s| s.object)
    };
    let source = seal(&observation)?;
    let normalized = json!({"observation":observation, "source_receipt":source,
        "learning_source":{"kind":"cas_object","reference":format!("operation:{op}"),"digest":source.digest}});
    let evidence = seal(&normalized)?;
    let object = seal(&json!({}))?;
    let mut task = TaskRecord::subject_root(id, agent, object.clone(), head.committed_at);
    task.kind = kind.into();
    task.definition_version = 7;
    task.created_by_step_id = Some(step);
    task.state = TaskState::Terminal {
        outcome_ref: evidence.clone(),
    };
    task.memos.insert("native_operation_id".into(), json!(op));
    let result = TaskResult {
        schema_version: 1,
        result_id,
        task_id: id,
        task_revision: task.task_revision,
        task_record_revision: task.record_revision,
        invocation_id: EntityId::new(),
        operation_id: op,
        receipt_id: EntityId::new(),
        outcome: TaskOutcome::Succeeded,
        result: Some(normalized),
        evidence_ref: evidence,
        commit_ref: head.committed_at,
    };
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(task);
    batch.operation_upserts.push(OperationRecord {
        record_schema_version: 1,
        operation_id: op,
        record_revision: RecordRevision(0),
        task_id: id,
        logical_key: id.to_string(),
        operation_name: kind.into(),
        input_schema_version: 1,
        output_schema_version: 1,
        final_input_ref: object.clone(),
        input_digest: object.digest.clone(),
        contract_ref: OperationContractRef {
            plugin_id: EntityId::new(),
            artifact_digest: object.digest.clone(),
            contract_digest: object.digest.clone(),
            receipt_reader_ref: VersionRef {
                artifact: ArtifactRef {
                    digest: object.digest.clone(),
                    locator: object.locator.clone(),
                },
                symbol: "fixture".into(),
                schema: object.codec.clone(),
            },
        },
        resource_bindings_ref: object.clone(),
        authority_ref: AuthorityRef {
            delegation_id: id,
            delegation_revision: RecordRevision(0),
            decision_ref: EntityId::new(),
        },
        acceptance_predicate_ref: object.clone(),
        retry_contract_ref: object,
        checkpoint_scope_ref: None,
        state: OperationState::Resolved,
        outcome: Some(OperationOutcome::Succeeded),
        outcome_conflict: false,
        effect_status: EffectStatus::None,
        retry_of: None,
        compensates: None,
        possible_duplicate_of: vec![],
        prepared_commit: head.committed_at,
        evidence_through: None,
    });
    store.commit(batch)?;
    let conn = Connection::open(db)?;
    conn.execute("INSERT INTO subject_intents(intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,created_seq,updated_seq) VALUES(?1,?2,?3,'delegation',?4,'{}','fixture','settled',1,1)", params![id.to_string(),step.to_string(),agent.to_string(),format!("shenko.task/native/{kind}/7")])?;
    conn.execute("INSERT INTO task_results(result_id,task_id,agent_id,kind,data,commit_seq) VALUES(?1,?2,?3,'native_child',?4,1)", params![result_id.to_string(),id.to_string(),agent.to_string(),serde_json::to_string(&result)?])?;
    store.append_subject_raw_fact(
        head,
        EntityId::new(),
        "assistant",
        &json!({"v":1,"text":"查阅档案。","request_id":request}),
    )?;
    store.append_subject_raw_fact(head,EntityId::derived("shenko.native-call-fact.v1", id.0.as_bytes()),"tool_call",&json!({
        "v":1,"source":"subject_step","step_id":step,"text":call.arguments,"intent_id":id,"call_id":call.id,"tool":call.name,"native_exchange":exchange
    }))?;
    let event = InboxEvent {
        event_id: result_id,
        kind: InboxEventKind::TaskResult,
        created_at: chrono::Utc::now(),
        source: "native-child".into(),
        payload: serde_json::to_value(&result)?,
    };
    Ok(store.append_subject_raw_fact(head,result_id,"tool_result",&json!({
        "v":1,"inbox_event":event,"text":serde_json::to_string(&result)?,"operation_id":op,"intent_id":id,
        "call_id":call.id,"tool":call.name,"native_exchange":exchange,"is_error":false,"evidence":result
    }))?)
}
