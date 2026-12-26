//! 真实主体对照共用的临时安装和合成渠道输入。
use serde_json::{Value, json};
use shenko_store::Store;
use shenko_types::commit::CommitRef;
use shenko_types::ids::{BranchId, ControllerEpoch, EntityId, LedgerSeq, RecordRevision, RuntimeGeneration};
use shenko_types::subject::{
    GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState,
};
use shenko_types::task::TaskRecord;

pub const BOT_QQ: u64 = 10000;

pub struct TempDir(pub std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn group_payload(group_id: u64, user_id: u64, nickname: &str, text: &str, msg_id: i64) -> Value {
    json!({
        "post_type": "message",
        "message_type": "group",
        "self_id": BOT_QQ,
        "group_id": group_id,
        "user_id": user_id,
        "message_id": msg_id,
        "sender": { "user_id": user_id, "nickname": nickname },
        "raw_message": text,
        "message": text,
    })
}

pub fn init_subject(store: &Store) -> Result<SubjectBranchHead, String> {
    let agent = EntityId::new();
    let genesis_id = EntityId::new();
    let first_id = EntityId::new();
    let ledger_id = store.ledger.ledger_id();
    let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
    let object = store
        .cas
        .seal_object(b"continuity ab fixture", "text/plain", "fixture", "raw", 1)
        .map_err(|e| e.to_string())?
        .object;
    let genesis = SubjectGenesis {
        genesis_id,
        subject_id: agent,
        bootstrap_id: EntityId::new(),
        launch_id: EntityId::new(),
        seed_manifest_ref: object.clone(),
        initial_profile_ref: object.clone(),
        home_manifest_ref: object.clone(),
        bootstrap_event_ref: object.clone(),
        created_commit: precommit,
    };
    let head = SubjectBranchHead {
        branch_origin: None,
        agent_id: agent,
        branch_id: BranchId::new(),
        subject_root_task_id: EntityId::new(),
        controller_epoch: ControllerEpoch(1),
        software_generation: RuntimeGeneration("continuity-ab".into()),
        genesis_ref: GenesisRef { ledger_id, genesis_id },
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
    let root = TaskRecord::subject_root(head.subject_root_task_id, agent, object, precommit);
    store
        .initialize_genesis(&genesis, &head, &first, &root)
        .map_err(|e| e.to_string())?;
    Ok(store.load_subject(agent).map_err(|e| e.to_string())?.0)
}
