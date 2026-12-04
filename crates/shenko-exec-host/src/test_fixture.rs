#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
use anyhow::Result;
#[cfg(test)]
use shenko_store::Store;
#[cfg(test)]
use shenko_types::{
    commit::CommitRef,
    ids::*,
    object::ObjectRef,
    operation::AuthorityRef,
    subject::{SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState},
    task::TaskRecord,
};

#[cfg(test)]
pub(crate) fn store_with_subject(
    tag: &str,
) -> Result<(
    std::path::PathBuf,
    Arc<Store>,
    EntityId,
    AuthorityRef,
    TaskRecord,
)> {
    let dir = std::env::temp_dir().join(format!("shenko-{tag}-{}", EntityId::new()));
    std::fs::create_dir_all(&dir)?;
    let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
    let ledger_id = store.ledger.ledger_id();
    let agent_id = EntityId::new();
    let genesis_id = EntityId::new();
    let installation_id = EntityId::new();
    let seal = |value: &serde_json::Value| -> Result<ObjectRef> {
        Ok(store
            .cas
            .seal_object(
                &serde_json::to_vec(value)?,
                "application/json",
                "test",
                "json",
                1,
            )?
            .object)
    };
    let seed_manifest = seal(&serde_json::json!({ "kind": "seed_manifest" }))?;
    let genesis = SubjectGenesis {
        genesis_id,
        subject_id: agent_id,
        bootstrap_id: EntityId::new(),
        launch_id: EntityId::new(),
        seed_manifest_ref: seed_manifest.clone(),
        initial_profile_ref: seal(&serde_json::json!({ "kind": "model_profile" }))?,
        home_manifest_ref: seal(&serde_json::json!({ "kind": "home" }))?,
        bootstrap_event_ref: seal(&serde_json::json!({
            "event": "bootstrap",
            "kind": "genesis",
            "installation_id": installation_id,
            "seed_manifest_ref": seed_manifest,
        }))?,
        created_commit: CommitRef::new(ledger_id, LedgerSeq(0)),
    };
    let first_step_id = EntityId::new();
    let branch_id = BranchId::new();
    let generation = RuntimeGeneration::new(format!("gen-{tag}"));
    let head = SubjectBranchHead {
        branch_origin: None,
        agent_id,
        branch_id: branch_id.clone(),
        subject_root_task_id: EntityId::new(),
        controller_epoch: ControllerEpoch(1),
        software_generation: generation.clone(),
        genesis_ref: shenko_types::subject::GenesisRef {
            ledger_id,
            genesis_id,
        },
        committed_step_no: 0,
        committed_step_id: None,
        committed_at: CommitRef::new(ledger_id, LedgerSeq(0)),
        next_step_id: first_step_id,
        mode: SubjectMode::Active,
        mode_reason_ref: None,
        record_revision: RecordRevision(0),
    };
    let first_step = SubjectStep {
        step_id: first_step_id,
        branch_id: branch_id.clone(),
        step_no: 1,
        expected_parent_commit: genesis.created_commit,
        controller_epoch: ControllerEpoch(1),
        software_generation: generation,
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
    let root_task = TaskRecord::subject_root(
        head.subject_root_task_id,
        agent_id,
        seed_manifest,
        genesis.created_commit,
    );
    store.initialize_genesis_with(&genesis, &head, &first_step, &root_task, None)?;
    store.start_subject_dispatcher()?;
    let authority = AuthorityRef {
        delegation_id: root_task.task_id,
        delegation_revision: RecordRevision(0),
        decision_ref: EntityId(branch_id.0),
    };
    Ok((dir, store, agent_id, authority, root_task))
}
