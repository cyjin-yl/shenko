//! 只给临时测试库植入已结束的合成历史。起因只存在于模型回执，绝不写入事件正文。
use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::json;
use shenko_store::Store;
use shenko_types::{
    ids::EntityId,
    output::ProviderToolCall,
    subject::{SubjectBranchHead, SubjectModelOutcome, SubjectStepState},
};

pub fn past(
    store: &Store,
    db: &std::path::Path,
    head: &mut SubjectBranchHead,
    count: u64,
    message: &str,
    reason: &str,
) -> Result<Vec<EntityId>> {
    let mut conn = Connection::open(db)?;
    let tx = conn.transaction()?;
    let branch = head.branch_id.0.to_string();
    let (_, mut planned) = store.load_subject(head.agent_id)?;
    let mut ids = Vec::new();
    let seal = |bytes: &[u8]| {
        store
            .cas
            .seal_object(bytes, "application/json", "fixture", "json", 1)
            .map(|s| s.object)
    };
    let mut seq = store
        .append_subject_raw_fact(
            head,
            EntityId::new(),
            "assistant",
            &json!({"v":1,"text":"早上好"}),
        )?
        .seq;
    let mut append = |kind: &str, role: &str, data: serde_json::Value| -> Result<(String, i64)> {
        let id = if kind == "tool_call" {
            let intent: EntityId = serde_json::from_value(data["intent_id"].clone())?;
            EntityId::derived("shenko.native-call-fact.v1", intent.0.as_bytes())
        } else {
            EntityId::new()
        }
        .to_string();
        seq += 1;
        tx.execute("INSERT INTO session_events(event_id,session_id,seq,event_type,role,data) VALUES(?1,?2,?3,?4,?5,?6)",params![id,branch,seq,kind,role,data.to_string()])?;
        Ok((id, seq))
    };
    for n in 1..=count {
        let mut step = planned.clone();
        step.step_no = n;
        let id = EntityId::new();
        ids.push(id);
        step.step_id = id;
        step.state = SubjectStepState::Committed;
        step.commit_ref = Some(head.committed_at);
        let request_id = EntityId::new();
        step.active_request_id = Some(request_id);
        let focus = n == 2;
        let text = if focus {
            "上午十一点发起了扣1实验"
        } else {
            "整理书架"
        };
        let result_ref = seal(text.as_bytes())?;
        step.model_result_ref = Some(result_ref.clone());
        let call = ProviderToolCall {
            id: format!("call-{n}"),
            name: "send".into(),
            arguments: json!({"text":"在吗，回的扣1","goal":"试探回应"}).to_string(),
        };
        let outcome = SubjectModelOutcome {schema_version:3,request_id,result_ref,stop_reason:if focus {"tool_calls"} else {"stop"}.into(),
            tool_calls:if focus {vec![call.clone()]} else {vec![]},usage:Some(json!({"total_tokens":123})),
            raw_response:json!({"model":"fixture","choices":[{"message":{"content":text,"reasoning_content":if focus {reason} else {"整理书架"}}}]}).to_string()};
        step.model_outcome_ref = Some(seal(&serde_json::to_vec(&outcome)?)?);
        let source = EntityId::new();
        let event = json!({"event_id":source,"source":"group","kind":"message","created_at":"2026-12-26T03:00:00Z","payload":{"actor":{"display_name":"小松"},"content":{"text":message}}});
        if focus {
            step.input_plan_ref = Some(
                store
                    .cas
                    .seal_object(
                        &serde_json::to_vec(&json!({"events":[event]}))?,
                        "application/json",
                        "fixture",
                        "subject_step_input",
                        17,
                    )?
                    .object,
            );
        }
        tx.execute("INSERT INTO subject_steps(step_id,branch_id,step_no,state,data,updated_commit_seq,created_at) VALUES(?1,?2,?3,'committed',?4,?3,datetime('now','-8 hours'))",params![id.to_string(),branch,n,serde_json::to_string(&step)?])?;
        if focus {
            let (raw, seq) = append(
                "user",
                "user",
                json!({"v":1,"inbox_event":event,"text":message}),
            )?;
            tx.execute(
                "INSERT INTO subject_raw_inputs VALUES(?1,?2,?3,?4,?5,1)",
                params![id.to_string(), source.to_string(), raw, branch, seq],
            )?;
        }
        append(
            "assistant",
            "assistant",
            json!({"v":1,"text":text,"step_id":id,"step_no":n,"request_id":request_id,"model_result_ref":step.model_result_ref,"model_outcome_ref":step.model_outcome_ref}),
        )?;
        if focus {
            let exchange = json!({"step_id":id,"request_id":request_id,"action_id":call.action_id(request_id)});
            append(
                "tool_call",
                "assistant",
                json!({"v":1,"step_id":id,"intent_id":call.action_id(request_id),"native_exchange":exchange,"tool":call.name,"call_id":call.id,"text":call.arguments}),
            )?;
            append(
                "tool_result",
                "tool",
                json!({"v":1,"intent_id":call.action_id(request_id),"native_exchange":exchange,"tool":call.name,"call_id":call.id,"is_error":false,"evidence":{"status":"sent","answer":"已经送达"},"text":"回执"}),
            )?;
        }
    }
    head.committed_step_id = ids.last().copied();
    head.committed_step_no = count;
    planned.step_no = count + 1;
    tx.execute(
        "UPDATE subject_steps SET step_no=?1,data=?2 WHERE step_id=?3",
        params![
            planned.step_no,
            serde_json::to_string(&planned)?,
            planned.step_id.to_string()
        ],
    )?;
    tx.execute("UPDATE subject_branch_heads SET committed_step_no=?1,committed_step_id=?2,data=?3 WHERE branch_id=?4",params![count,head.committed_step_id.map(|id|id.to_string()),serde_json::to_string(head)?,branch])?;
    tx.commit()?;
    Ok(ids)
}
