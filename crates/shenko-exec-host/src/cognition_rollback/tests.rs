//! G58: a self-modification leaves a reason-bearing attitude record, and a
//! rollback is a step on the append-only version chain.
//!
//! These run the real installation authority (a real `Node` over its own
//! SQLite store), the real store ledger, and the real write and judgement
//! children. Nothing here decides what a unit means: the assertions are about
//! which durable records exist after a self-modification.

use super::*;
use crate::{CognitionJudgeHandler, CognitionWriteHandler};
use parking_lot::Mutex;
use shenko_awareness_core::CognitionUnit;
use shenko_types::cognition::CAP_SUBJECT_FRAME;
use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
use shenko_node::Node;
use shenko_types::agent::CallContext;
use shenko_types::cognition::ReasonReading;
use shenko_types::commit::CommitRef;
use shenko_types::ids::{
    ControllerEpoch, LedgerSeq, RecordRevision, RuntimeGeneration, TaskRevision,
};
use shenko_types::object::ObjectRef;
use shenko_types::operation::AuthorityRef;
use shenko_types::store::WriteBatch;
use shenko_types::task::{
    DispatchEligibility, RunMode, TaskInvocation, TaskOwner, TaskRecord, TaskState,
};

/// One throwaway installation with the children a self-modification uses.
struct Fixture {
    store: Arc<Store>,
    catalog: Arc<CognitionCatalog>,
    write: CognitionWriteHandler,
    judge: CognitionJudgeHandler,
    rollback: CognitionRollback,
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("shenko-self-mod-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).expect("fixture directory");
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas")).expect("store"));
        let node = Arc::new(Mutex::new(Node::open(&dir.join("node")).expect("node")));
        let catalog = Arc::new(CognitionCatalog::new(node));
        let write = CognitionWriteHandler::new(
            Arc::clone(&store),
            Arc::clone(&catalog),
            dir.join("cognition"),
            None,
        );
        let judge = CognitionJudgeHandler::new(Arc::clone(&store), Arc::clone(&catalog), None);
        let rollback = CognitionRollback::new(Arc::clone(&store), Arc::clone(&catalog));
        Self {
            store,
            catalog,
            write,
            judge,
            rollback,
        }
    }

    fn task(
        &self,
        descriptor: &NativeTaskDescriptor,
        input_ref: &ObjectRef,
    ) -> (TaskRecord, TaskInvocation) {
        let task_id = EntityId::new();
        let invocation_id = EntityId::new();
        let epoch = ControllerEpoch(1);
        let agent_id = EntityId::new();
        let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
        let task = TaskRecord {
            record_schema_version: 1,
            task_id,
            task_revision: TaskRevision(0),
            record_revision: RecordRevision(0),
            agent_id,
            conversation_id: agent_id,
            owner: TaskOwner::Task { id: EntityId::new() },
            background: false,
            kind: descriptor.kind.clone(),
            definition_version: descriptor.definition_version,
            implementation_ref: descriptor.implementation_ref.clone(),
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
        batch.task_upserts.push(task.clone());
        self.store.commit(batch).expect("task commit");
        let invocation = TaskInvocation {
            task_id,
            task_revision: TaskRevision(0),
            record_revision: RecordRevision(0),
            invocation_id,
            epoch,
            software_generation: RuntimeGeneration::default(),
            worker_id: EntityId::new(),
            node_id: EntityId::new(),
        };
        (task, invocation)
    }

    fn native(
        &self,
        task: TaskRecord,
        invocation: TaskInvocation,
        input: serde_json::Value,
    ) -> NativeTaskInvocation {
        let task_id = task.task_id;
        let mut context = CallContext::new_system(RuntimeGeneration::default());
        context.task_id = Some(task_id);
        context.invocation_id = Some(invocation.invocation_id);
        context.controller_epoch = invocation.epoch;
        let authority = AuthorityRef {
            delegation_id: task_id,
            delegation_revision: RecordRevision(0),
            decision_ref: EntityId::new(),
        };
        NativeTaskInvocation {
            context,
            task_invocation: invocation,
            task,
            operation_id: EntityId::new(),
            authority,
            input,
            child_tools: None,
            cancellation: Default::default(),
        }
    }

    fn input_ref(&self, value: &serde_json::Value) -> ObjectRef {
        self.store
            .cas
            .seal_object(
                &serde_json::to_vec(value).expect("input json"),
                "application/json",
                "native-cognition",
                "fixture-input",
                1,
            )
            .expect("sealed input")
            .object
    }

    fn result_of(&self, operation_id: EntityId) -> serde_json::Value {
        let evidence = self
            .store
            .external_operation_evidence(operation_id)
            .expect("evidence");
        let receipt = evidence.last().expect("one result receipt");
        let object = receipt.normalized_ref.as_ref().expect("normalized result");
        serde_json::from_slice(&self.store.cas.read_object(&object.digest).expect("result bytes"))
            .expect("result json")
    }

    /// Run one authored write through the write child.
    async fn write_request(
        &self,
        input: serde_json::Value,
    ) -> Result<(serde_json::Value, EntityId)> {
        let input_ref = self.input_ref(&input);
        let descriptor = self.write.descriptor()?;
        let (task, invocation) = self.task(&descriptor, &input_ref);
        let agent_id = task.agent_id;
        let operation = self
            .write
            .execute(self.native(task, invocation, input))
            .await
            .expect("write operation");
        Ok((self.result_of(operation.operation_id), agent_id))
    }

    /// Run one judgement through the judgement child.
    async fn judge_request(
        &self,
        input: serde_json::Value,
    ) -> Result<(serde_json::Value, EntityId)> {
        let input_ref = self.input_ref(&input);
        let descriptor = self.judge.descriptor()?;
        let (task, invocation) = self.task(&descriptor, &input_ref);
        let agent_id = task.agent_id;
        let operation = self
            .judge
            .execute(self.native(task, invocation, input))
            .await
            .expect("judge operation");
        Ok((self.result_of(operation.operation_id), agent_id))
    }

    fn version(&self, unit_id: &str, revision: &str, artifact: &str) -> CognitionUnit {
        self.catalog
            .versions(unit_id)
            .expect("versions")
            .into_iter()
            .find(|unit| unit.revision == revision && unit.artifact_digest == artifact)
            .expect("retained version")
    }
}

/// One revision of the unit that provides the subject's own role frame.
fn frame_input(
    unit_id: &str,
    revision: &str,
    body: &str,
    supersedes: Option<(&str, &str, &str)>,
) -> serde_json::Value {
    let mut input = serde_json::json!({
        "unit_id": unit_id,
        "revision": revision,
        "kind": "awareness",
        "title": "Subject role frame",
        "capability_card": "who the subject is",
        "body": body,
        "provides": [CAP_SUBJECT_FRAME],
        "enabled": true,
    });
    if let Some((revision, artifact_digest, reason)) = supersedes {
        input["supersedes"] = serde_json::json!([{
            "revision": revision,
            "artifact_digest": artifact_digest,
            "reason": reason,
        }]);
    }
    input
}

/// G58 (1): a mind-frame revision leaves an attitude row whose reason is
/// present, and the row points at the exact version the harness now reads.
#[tokio::test]
async fn a_mind_frame_revision_leaves_an_attitude_row_with_its_reason() -> Result<()> {
    let fixture = Fixture::new();
    let unit = format!("subject-frame-{}", EntityId::new());
    let (first, _) = fixture
        .write_request(frame_input(&unit, "1", "你是这个主体。", None))
        .await?;
    assert_eq!(first["status"], "ok", "write failed: {first}");
    assert_eq!(
        first["attitude"]["status"], "not_applicable",
        "a first version replaces nothing: {first}"
    );
    let v1 = first["artifact_digest"].as_str().expect("v1 digest").to_string();

    let (second, agent_id) = fixture
        .write_request(frame_input(
            &unit,
            "2",
            "你是这个主体，说话前先核实。",
            Some(("1", &v1, "the first frame let the subject answer before checking")),
        ))
        .await?;
    assert_eq!(second["status"], "ok", "revision failed: {second}");
    assert_eq!(
        second["attitude"]["status"], "recorded",
        "the capability-changing revision wrote no attitude: {second}"
    );
    let v2 = second["artifact_digest"].as_str().expect("v2 digest").to_string();

    // The production path really changed what the harness reads.
    match fixture.catalog.capability_unit(CAP_SUBJECT_FRAME)? {
        shenko_awareness_core::CapabilityUnit::Installed {
            unit_id,
            revision,
            body,
        } => {
            assert_eq!(unit_id, unit);
            assert_eq!(revision, "2");
            assert_eq!(body, "你是这个主体，说话前先核实。");
        }
        other => panic!("the revised frame is not the provider the harness reads: {other:?}"),
    }

    // The durable row: on the new version's own content, naming the version
    // it replaced, and carrying a reason beyond that identity.
    let rows = fixture
        .store
        .attitudes_for(agent_id, &Digest(v2.clone()))?;
    assert_eq!(rows.len(), 1, "expected exactly one attitude row: {rows:?}");
    let row = &rows[0];
    assert_eq!(row.role.kind(), "revision");
    assert_eq!(
        row.role.revision_parent().map(|digest| digest.0.as_str()),
        Some(v1.as_str()),
        "the revision does not name the version it replaced"
    );
    assert_ne!(
        row.reading(),
        ReasonReading::Unstated,
        "the attitude row states no reason"
    );
    let stated = row
        .reasons
        .iter()
        .filter(|reason| !reason.stops_at(&Digest(v1.clone())))
        .count();
    assert!(stated >= 1, "the only reason is the superseded identity: {row:?}");
    // The reason is content this installation holds, not a bare claim.
    for reason in &row.reasons {
        if let shenko_types::cognition::ReasonTermination::Content(digest) = &reason.termination {
            assert!(
                fixture.store.content(digest)?.is_some(),
                "a reason pointer names content this installation does not hold: {digest}"
            );
        }
    }
    Ok(())
}

/// G58 (1b): a harness-read revision without a reason is refused before the
/// installation changes and no attitude row is written.
#[tokio::test]
async fn a_harness_frame_revision_without_a_reason_is_refused_before_install() -> Result<()> {
    let fixture = Fixture::new();
    let unit = format!("subject-frame-{}", EntityId::new());
    let (first, _) = fixture
        .write_request(frame_input(&unit, "1", "你是这个主体。", None))
        .await?;
    assert_eq!(first["status"], "ok", "{first}");
    let v1 = first["artifact_digest"].as_str().expect("v1 digest").to_string();

    let (refused, agent_id) = fixture
        .write_request(frame_input(
            &unit,
            "2",
            "你是这个主体，说话前先核实。",
            Some(("1", &v1, "   ")),
        ))
        .await?;
    assert_eq!(refused["status"], "failed", "{refused}");
    assert_eq!(refused["error"]["code"], "attitude_reason_required");
    assert_eq!(fixture.catalog.versions(&unit)?.len(), 1);
    assert_eq!(
        fixture.catalog.lineage(&unit)?["current"]["revision"],
        serde_json::json!("1")
    );
    assert!(fixture.store.attitudes_for(agent_id, &Digest(v1))?.is_empty());
    Ok(())
}

/// G58 (2): returning to an older version appends a step to the version chain
/// and is readable through the lineage; nothing is deleted or overwritten.
#[tokio::test]
async fn a_rollback_is_an_append_only_version_chain_step() -> Result<()> {
    let fixture = Fixture::new();
    let unit = format!("subject-frame-{}", EntityId::new());
    let (first, _) = fixture
        .write_request(frame_input(&unit, "1", "你是这个主体。", None))
        .await?;
    let v1 = first["artifact_digest"].as_str().expect("v1 digest").to_string();
    let (second, agent_id) = fixture
        .write_request(frame_input(
            &unit,
            "2",
            "你是这个主体，说话前先核实。",
            Some(("1", &v1, "the first frame let the subject answer before checking")),
        ))
        .await?;
    let v2 = second["artifact_digest"].as_str().expect("v2 digest").to_string();
    assert_eq!(second["attitude"]["status"], "recorded", "{second}");

    let v1_bytes = fixture.catalog.version_bytes(&unit, "1", &Digest(v1.clone()))?;
    let v2_bytes = fixture.catalog.version_bytes(&unit, "2", &Digest(v2.clone()))?;
    let before = fixture.catalog.lineage(&unit)?;
    let chain_before = before["chain"].as_array().expect("chain").len();

    let receipt = fixture.rollback.rollback(
        agent_id,
        &unit,
        "1",
        &Digest(v1.clone()),
        Some("the second frame made the subject check every answer and stalled it"),
    )?;
    assert_eq!(receipt["step"]["rolled_back"], serde_json::json!(true));
    assert_eq!(receipt["step"]["chain_step_appended"], serde_json::json!(1));

    // The chain grew by exactly one node naming the version returned to.
    let after = fixture.catalog.lineage(&unit)?;
    let chain_after = after["chain"].as_array().expect("chain");
    assert_eq!(chain_after.len(), chain_before + 1, "the chain did not grow");
    assert_eq!(
        chain_after.last().expect("newest node")["revision"],
        serde_json::json!("1")
    );
    assert_eq!(
        after["current"]["revision"],
        serde_json::json!("1"),
        "the installation still offers the version the subject left"
    );

    // Nothing was deleted or overwritten: both versions stay retained and
    // readable at their exact bytes.
    assert_eq!(fixture.catalog.versions(&unit)?.len(), 2);
    assert_eq!(
        fixture.catalog.version_bytes(&unit, "1", &Digest(v1.clone()))?,
        v1_bytes
    );
    assert_eq!(
        fixture.catalog.version_bytes(&unit, "2", &Digest(v2.clone()))?,
        v2_bytes
    );
    assert!(
        !fixture.version(&unit, "2", &v2).current,
        "the version the subject left behind is still offered as current"
    );

    // The rollback is readable through the cognition version chain too, and
    // the harness reads the restored frame again.
    let rows = fixture
        .store
        .attitudes_for(agent_id, &Digest(v1.clone()))?;
    assert_eq!(rows.len(), 1, "the rollback left no attitude: {rows:?}");
    assert_eq!(
        rows[0].role.revision_parent().map(|digest| digest.0.as_str()),
        Some(v2.as_str())
    );
    assert_ne!(rows[0].reading(), ReasonReading::Unstated);
    assert!(
        !fixture
            .store
            .revision_chain(agent_id, &Digest(v1.clone()))?
            .is_empty(),
        "the rollback step is not on the revision chain"
    );
    match fixture.catalog.capability_unit(CAP_SUBJECT_FRAME)? {
        shenko_awareness_core::CapabilityUnit::Installed { revision, body, .. } => {
            assert_eq!(revision, "1");
            assert_eq!(body, "你是这个主体。");
        }
        other => panic!("the rollback did not restore what the harness reads: {other:?}"),
    }

    // A rollback without a reason is refused before anything moves.
    let chain_before_refusal = fixture.catalog.lineage(&unit)?["chain"]
        .as_array()
        .expect("chain")
        .len();
    let refused = fixture.rollback.rollback(agent_id, &unit, "2", &Digest(v2.clone()), None);
    let error = refused.expect_err("a reasonless rollback was applied");
    assert!(
        format!("{error:#}").contains("must carry a reason"),
        "the refusal does not name the missing reason: {error:#}"
    );
    assert_eq!(
        fixture.catalog.lineage(&unit)?["current"]["revision"],
        serde_json::json!("1"),
        "a refused rollback moved the selection"
    );
    assert_eq!(
        fixture.catalog.lineage(&unit)?["chain"]
            .as_array()
            .expect("chain")
            .len(),
        chain_before_refusal,
        "a refused rollback appended a chain step"
    );
    Ok(())
}

/// G58 (3): an adoption without a reason is refused and writes no attitude
/// row, while the same adoption with a reason writes one.
#[tokio::test]
async fn an_adoption_without_a_reason_writes_no_attitude_row() -> Result<()> {
    let fixture = Fixture::new();
    let unit = format!("awareness.reason-{}", EntityId::new());
    let (written, _) = fixture
        .write_request(serde_json::json!({
            "unit_id": unit,
            "revision": "1",
            "kind": "awareness",
            "title": "Check before believing",
            "capability_card": "measure before believing",
            "body": "没核实过就保持不确定。",
        }))
        .await?;
    assert_eq!(written["status"], "ok", "write failed: {written}");
    let artifact = written["artifact_digest"]
        .as_str()
        .expect("artifact digest")
        .to_string();
    let observation = fixture
        .catalog
        .register_observation(
            &unit,
            "1",
            &Digest(artifact.clone()),
            "report",
            b"a report this installation holds",
        )
        .expect("observation")["digest"]
        .as_str()
        .expect("observation digest")
        .to_string();

    let evidence = serde_json::json!([{"kind": "observation", "digest": observation}]);
    let (refused, agent_id) = fixture
        .judge_request(serde_json::json!({
            "unit_id": unit,
            "revision": "1",
            "artifact_digest": artifact,
            "decision": "adopt",
            "method": "sandbox_comparison",
            "evidence": evidence.clone(),
        }))
        .await?;
    assert_eq!(refused["status"], "failed", "{refused}");
    assert_eq!(refused["error"]["code"], "attitude_reason_required");
    assert!(
        fixture.version(&unit, "1", &artifact).adoption.is_none(),
        "a reasonless adoption was recorded"
    );
    assert!(
        fixture
            .store
            .attitudes_for(agent_id, &Digest(artifact.clone()))?
            .is_empty(),
        "a refused adoption left an attitude row behind"
    );

    // The same adoption, with the subject's reason, is recorded.
    let (recorded, agent_id) = fixture
        .judge_request(serde_json::json!({
            "unit_id": unit,
            "revision": "1",
            "artifact_digest": artifact,
            "decision": "adopt",
            "method": "sandbox_comparison",
            "evidence": evidence,
            "notes": "the comparison measured both conditions and the candidate was the one that helped",
        }))
        .await?;
    assert_eq!(recorded["status"], "ok", "{recorded}");
    assert_eq!(
        recorded["attitude"]["status"], "recorded",
        "the reasoned adoption wrote no attitude: {recorded}"
    );
    let rows = fixture
        .store
        .attitudes_for(agent_id, &Digest(artifact.clone()))?;
    assert_eq!(rows.len(), 1, "expected exactly one adoption attitude: {rows:?}");
    assert_eq!(rows[0].role.kind(), "adoption");
    assert_ne!(rows[0].reading(), ReasonReading::Unstated);
    Ok(())
}
