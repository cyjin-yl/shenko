//! Channel publication facts and the shared channel operation ledger.
//!
//!
//! The Store owns the GENERIC facts of a channel publication: the intent, the
//! operation, the attempt, the receipt and the subject-readable summary of
//! gaps, health and outcomes. It does not own the platform action, its
//! parameters, its acceptance predicate or its credentials — those belong to
//! the channel plugin and travel with the `ChannelDispatch` the plugin
//! produced.
//!
//! Two facts stay apart on purpose:
//!
//! * a publication that no installed channel serves was NEVER dispatched. It
//!   is refused with effect `none`; it is not an unknown remote effect and
//!   it never stops the runtime;
//! * a publication whose request may have reached the platform is `unknown`.
//!   It stays unknown until a receipt or a reconciliation settles it, and it
//!   is never repeated automatically.
use anyhow::{Context as _, Result, ensure};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shenko_types::channel::{ChannelDispatch, ChannelReceipt, UnknownChannelResponse};
use shenko_types::commit::CommitRef;
use shenko_types::evidence::ObservationLevel;
use shenko_types::ids::{ControllerEpoch, EntityId, LedgerSeq, RecordRevision, TaskRevision};
use shenko_types::object::{ArtifactRef, Digest, ObjectRef, SchemaRef, VersionedRef};
use shenko_types::operation::{
    AttemptDispatchStage, AttemptRecord, AuthorityRef, EffectStatus, OperationContractRef,
    OperationOutcome, OperationRecord, OperationState, ResourceBindings,
};
use shenko_types::subject::{PublicationIntent, SubjectBranchHead, SubjectMode, SubjectStep};
use shenko_types::task::{DispatchEligibility, RunMode, TaskRecord, TaskState};

use crate::store::Store;

/// The version of the sealed publication-target record this Store accepts.
pub const PUBLICATION_TARGET_VERSION: u32 = 2;

/// The version of the sealed decision record this Store WRITES.
///
/// 9 adds the subject's acknowledgements of unknown external effects
/// (X11). Decisions sealed at 8 are still admitted verbatim: they
/// simply could not carry an acknowledgement, and their meaning does not
/// change (old bytes are not rewritten, old readings stay).
pub const DECISION_SCHEMA_VERSION: u32 = 9;
/// The longest platform answer that a receipt in the history repeats.
const MAX_PLATFORM_ANSWER_BYTES: usize = 4096;

/// Every committed decision schema this build still admits as a decision.
pub const ADMITTED_DECISION_SCHEMA_VERSIONS: [u32; 2] = [8, DECISION_SCHEMA_VERSION];

/// The first decision schema that can carry a reconciliation
/// acknowledgement. A schema-8 decision never can: admitting one would make
/// older readers silently drop a decision the subject actually took.
pub const RECONCILIATION_DECISION_SCHEMA_VERSION: u32 = 9;

/// The decision schema the ONE publication-target rewrite produces.
///
/// That cutover rewrote version-1 publication targets inside already sealed
/// decisions; it never added acknowledgements. Its migration record must keep
/// naming the version it actually produced (8), not the schema this build
/// writes today, or the ledger would claim a rewrite that never happened.
pub const PUBLICATION_TARGET_DECISION_VERSION: u32 = 8;

/// The decision schema whose publication targets carried no version. The
/// migration rewrites exactly these objects, and every reader that accepts a
/// rewritten decision (an obligation creation keeps its immutable reference to
/// the original object) authenticates that rewrite through this source
/// version and the two digests the migration recorded.
pub(crate) const LEGACY_DECISION_SCHEMA_VERSION: u32 = 7;

/// The version of the sealed parsed-output record this Store accepts.
pub const OUTPUT_SCHEMA_VERSION: u32 = 5;

pub(crate) fn output_schema_for(plan: &shenko_types::object::ObjectRef) -> u32 {
    if plan.codec.name == "subject_step_input" && matches!(plan.codec.major, 17..=20) { 6 } else { OUTPUT_SCHEMA_VERSION }
}

/// The contract of the generic channel publication operation.
///
/// It is channel-agnostic on purpose: the platform action, its parameters and
/// its acceptance predicate live in the plugin's operation contract.
pub(crate) const PARTICIPATION_CONTRACT: &str = "subject.participation/v1";

pub const CHANNEL_PUBLISH_CONTRACT: &str = "shenko.channel/publish/2";

/// Summary of one recently admitted inbound attachment whose bytes were sealed
/// into this store's CAS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedAttachmentSummary {
    pub event_id: EntityId,
    pub source: String,
    pub kind: String,
    pub name: Option<String>,
    pub mime: String,
    pub digest: Digest,
    pub bytes: u64,
}

/// The channel fact kinds the runtime records.
pub const CHANNEL_FACT_KINDS: &[&str] = &[
    "ingress_gap",
    "health",
    "publication_outcome",
    "attachment_locator",
    "admin_grant",
];

pub const CHANNEL_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS channel_runtime_facts(
 fact_id TEXT PRIMARY KEY,
 channel TEXT NOT NULL,
 account TEXT NOT NULL,
 kind TEXT NOT NULL,
 state TEXT NOT NULL,
 subject_ref TEXT,
 detail TEXT NOT NULL,
 revision INTEGER NOT NULL DEFAULT 0,
 created_seq INTEGER NOT NULL,
 updated_seq INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS channel_runtime_facts_pending
 ON channel_runtime_facts(channel,kind,state,created_seq);
CREATE TABLE IF NOT EXISTS channel_record_migrations(
 record_kind TEXT NOT NULL,
 record_id TEXT NOT NULL,
 from_version INTEGER NOT NULL,
 to_version INTEGER NOT NULL,
 source_digest TEXT NOT NULL,
 target_digest TEXT NOT NULL,
 migrated_seq INTEGER NOT NULL,
 PRIMARY KEY(record_kind,record_id));
"#;

/// One subject-readable channel fact.
///
/// The fact is a projection of what actually happened, not a second truth
/// store: the ingress ledger I stays with the plugin that owns it, and the
/// operation ledger stays with the Store.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelFact {
    pub fact_id: EntityId,
    pub channel: String,
    pub account: String,
    pub kind: String,
    pub state: String,
    pub subject_ref: Option<String>,
    pub detail: serde_json::Value,
    pub revision: u64,
    pub created_seq: u64,
    pub updated_seq: u64,
}

/// A new channel fact to record.
#[derive(Debug, Clone)]
pub struct NewChannelFact {
    pub channel: String,
    pub account: String,
    pub kind: String,
    pub state: String,
    pub subject_ref: Option<String>,
    pub detail: serde_json::Value,
}

/// A publication whose durable operation is armed and may be dispatched.
#[derive(Debug, Clone)]
pub struct ArmedPublication {
    pub operation_id: EntityId,
    pub attempt_id: EntityId,
    pub task_id: EntityId,
    pub account: String,
    pub armed_commit: CommitRef,
}

/// One sealed inconclusive channel receipt extracted read-only from CAS.
#[derive(Debug, Clone)]
pub struct SealedUnknownChannelReceipt {
    pub receipt: shenko_types::evidence::EvidenceReceipt,
    pub response: UnknownChannelResponse,
    pub observed_at: chrono::DateTime<chrono::Utc>,
}

/// Cursor position into [`Store::reconciling_channel_publications`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconcilingChannelCursor {
    pub updated_commit_seq: u64,
    pub operation_id: EntityId,
}

/// One reconciling external channel publication operation with unknown effect
/// and its read-only sealed inconclusive response receipts.
#[derive(Debug, Clone)]
pub struct ReconcilingChannelPublication {
    pub operation: OperationRecord,
    pub attempt: AttemptRecord,
    pub all_receipts: Vec<shenko_types::evidence::EvidenceReceipt>,
    pub channel: String,
    pub action: shenko_types::channel::ChannelAction,
    pub platform_action: String,
    pub account: String,
    pub unknown_receipts: Vec<SealedUnknownChannelReceipt>,
    pub cursor: ReconcilingChannelCursor,
}

/// One bounded cursor page returned by [`Store::reconciling_channel_publications`].
#[derive(Debug, Clone)]
pub struct ReconcilingChannelPublicationPage {
    pub items: Vec<ReconcilingChannelPublication>,
    pub next_cursor: Option<ReconcilingChannelCursor>,
}

/// What the committed facts allow for one publication intent.
///
/// Only `Arm` authorizes the caller to touch the network. `Deferred` changes
/// nothing: the subject is paused, or the record is in a state this admission
/// cannot decide about.
/// `Undispatchable` is a committed fact that can never make this intent
/// dispatchable again; it is settled durably instead of being retried.
enum PublicationAdmission {
    NotReady,
    Deferred(&'static str),
    Undispatchable {
        kind: &'static str,
        reason: String,
    },
    Arm {
        task: TaskRecord,
        authoring_step: EntityId,
        epoch: ControllerEpoch,
    },
}

#[derive(Serialize)]
struct PublicationSendPlan {
    intent_id: EntityId,
    dispatch: ChannelDispatch,
    task: TaskRecord,
    authoring_step: EntityId,
    epoch: ControllerEpoch,
    attempt_id: EntityId,
    invocation_id: EntityId,
}

/// The result of one T1 attempt, after its transaction settled.
enum PublicationArm {
    Armed(ArmedPublication),
    Idle,
    Undispatchable {
        kind: &'static str,
        reason: String,
    },
}

impl Store {
    /// Record one subject-readable channel fact.
    pub fn record_channel_fact(&self, fact: &NewChannelFact) -> Result<EntityId> {
        let fact_id = EntityId::new();
        self.ledger.with_mutation(
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let seq = self.ledger.allocate_seq(&tx)?;
                tx.execute(
                    "INSERT INTO channel_runtime_facts(fact_id,channel,account,kind,state,subject_ref,detail,revision,created_seq,updated_seq)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,0,?8,?8)",
                    params![
                        fact_id.to_string(),
                        fact.channel,
                        fact.account,
                        fact.kind,
                        fact.state,
                        fact.subject_ref,
                        fact.detail.to_string(),
                        seq.0 as i64,
                    ],
                )?;
                tx.commit()?;
                Ok(fact_id)
            },
            |error: &anyhow::Error| {
                error.is::<rusqlite::Error>()
                    || error
                        .downcast_ref::<shenko_types::error::ShenkoError>()
                        .is_some_and(|error| matches!(error, shenko_types::error::ShenkoError::Storage(_)))
            },
        )
    }

    /// Read the newest `limit` subject-readable channel facts, oldest first.
    pub fn channel_facts(
        &self,
        channel: Option<&str>,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ChannelFact>> {
        let conn = self.ledger.conn.lock();
        let mut statement = conn.prepare(
            "SELECT fact_id,channel,account,kind,state,subject_ref,detail,revision,created_seq,updated_seq
             FROM channel_runtime_facts
             WHERE (?1 IS NULL OR channel=?1) AND (?2 IS NULL OR kind=?2)
             ORDER BY created_seq DESC,fact_id DESC LIMIT ?3",
        )?;
        let rows = statement
            .query_map(params![channel, kind, limit as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, i64>(9)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .rev()
            .map(
                |(
                    fact_id,
                    channel,
                    account,
                    kind,
                    state,
                    subject_ref,
                    detail,
                    revision,
                    created_seq,
                    updated_seq,
                )| {
                    Ok(ChannelFact {
                        fact_id: fact_id.parse()?,
                        channel,
                        account,
                        kind,
                        state,
                        subject_ref,
                        detail: serde_json::from_str(&detail)?,
                        revision: u64::try_from(revision)?,
                        created_seq: u64::try_from(created_seq)?,
                        updated_seq: u64::try_from(updated_seq)?,
                    })
                },
            )
            .collect()
    }

    /// 当前分支继承的参与约定。祖先只读到建立分支时已经提交的步骤。
    pub fn listening_conversations(&self, agent: EntityId, branch: EntityId) -> Result<Vec<shenko_types::subject::PolicyIntent>> {
        listening_conversations(&self.ledger.conn.lock(), agent, branch)
    }

    /// The committed publications the channel runtime may dispatch.
    /// A legacy `ready` row that already owns an operation is not dispatchable;
    /// it stays out of this index for operation reconciliation instead.
    pub fn ready_publications(&self, limit: usize) -> Result<Vec<PublicationIntent>> {
        let conn = self.ledger.conn.lock();
        let mut statement = conn.prepare("SELECT i.payload FROM subject_intents i
            JOIN subject_steps s ON s.step_id=i.step_id
            JOIN subject_branch_heads h ON h.agent_id=i.agent_id AND h.branch_id=s.branch_id
            WHERE i.kind='publication' AND i.state='ready'
              AND NOT EXISTS (
                  SELECT 1 FROM operations o WHERE o.operation_id=i.intent_id
              )
            ORDER BY i.created_seq,i.intent_id LIMIT ?1")?;
        let rows = statement.query_map([i64::try_from(limit)?], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(|data| Ok(serde_json::from_str(&data)?)).collect()
    }

    /// The sealed bytes of one attachment of an admitted channel message.
    pub fn admitted_attachment(&self, event_id: EntityId, attachment_id: &str) -> Result<Option<shenko_types::object::ObjectRef>> {
        let payload: Option<String> = self.ledger.conn.lock().query_row(
            "SELECT json_extract(data,'$.payload') FROM inbox_events WHERE event_id=?1",
            [event_id.to_string()], |row| row.get(0)).optional()?.flatten();
        let Some(payload) = payload else { return Ok(None) };
        let envelope: shenko_types::channel::ChannelEnvelope = serde_json::from_str(&payload)?;
        Ok(envelope.attachments.into_iter().find(|item| item.attachment_id == attachment_id).and_then(|item| item.object))
    }

    /// Recent admitted inbound attachments for `agent_id` whose bytes were
    /// sealed into CAS, newest first. Read-only over `inbox_events`.
    pub fn recent_admitted_attachments(
        &self,
        agent_id: EntityId,
        scan_events: usize,
        max_items: usize,
    ) -> Result<Vec<AdmittedAttachmentSummary>> {
        if scan_events == 0 || max_items == 0 {
            return Ok(Vec::new());
        }
        let rows: Vec<(String, String, String)> = {
            let conn = self.ledger.conn.lock();
            let mut stmt = conn.prepare(
                "SELECT event_id, source, data FROM inbox_events WHERE agent_id=?1 ORDER BY rowid DESC LIMIT ?2",
            )?;
            let mapped = stmt.query_map(
                params![agent_id.to_string(), i64::try_from(scan_events)?],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for (event_id_str, source, data) in rows {
            let Ok(event_id) = event_id_str.parse::<EntityId>() else {
                continue;
            };
            let Ok(raw) = serde_json::from_str::<serde_json::Value>(&data) else {
                continue;
            };
            let Some(payload) = raw.get("payload") else {
                continue;
            };
            if source == crate::web_input::WEB_INPUT_SOURCE {
                let Some(refs) = payload.get("attachment_refs").and_then(serde_json::Value::as_array) else {
                    continue;
                };
                for item in refs {
                    let Ok(att) = serde_json::from_value::<crate::web_attachment::WebAttachment>(item.clone()) else {
                        continue;
                    };
                    if att.validate().is_err() || !seen.insert(att.digest.clone()) {
                        continue;
                    }
                    let kind = if att.is_image() { "image" } else { "file" }.to_owned();
                    out.push(AdmittedAttachmentSummary {
                        event_id,
                        source: source.clone(),
                        kind,
                        name: Some(att.name),
                        mime: att.media_type,
                        digest: att.digest,
                        bytes: att.bytes,
                    });
                    if out.len() >= max_items {
                        return Ok(out);
                    }
                }
            } else if let Ok(envelope) = serde_json::from_value::<shenko_types::channel::ChannelEnvelope>(payload.clone()) {
                for att in envelope.attachments {
                    let Some(object) = att.object else {
                        continue;
                    };
                    if !seen.insert(object.digest.clone()) {
                        continue;
                    }
                    let mime = att
                        .mime
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or(object.media_type);
                    out.push(AdmittedAttachmentSummary {
                        event_id,
                        source: source.clone(),
                        kind: att.kind,
                        name: att.name,
                        mime,
                        digest: object.digest,
                        bytes: object.bytes,
                    });
                    if out.len() >= max_items {
                        return Ok(out);
                    }
                }
            }
        }
        Ok(out)
    }

    /// T1: claim the publication intent and arm its operation and attempt.
    ///
    /// The intent claim, the armed operation/attempt and the task projection
    /// commit in ONE transaction (X07). A crash can therefore never
    /// leave an intent claimed without the attempt that approves a send, so
    /// the outbox has no durable state that is neither dispatchable nor
    /// reconcilable. A repeated admission — or any intent that is not `ready`
    /// — returns `None` and never authorizes a second send.
    ///
    /// A `ready` intent that committed facts can never dispatch again (its
    /// task was cancelled, is terminal or parked, or its authoring step
    /// belongs to a superseded controller epoch) is settled durably as never
    /// dispatched with effect `none`. It is not a transport failure and it
    /// never stops the caller's dispatch loop; the subject can read the
    /// settled intent and decide again.
    pub fn arm_publication(
        &self,
        intent_id: EntityId,
        dispatch: &ChannelDispatch,
    ) -> Result<Option<ArmedPublication>> {
        let plan = {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction()?;
            match self.publication_admission(&tx, intent_id)? {
                PublicationAdmission::Arm { task, authoring_step, epoch } => Some(PublicationSendPlan {
                    intent_id, dispatch: dispatch.clone(), task, authoring_step, epoch,
                    attempt_id: EntityId::derived("publication-attempt-v1", intent_id.to_string().as_bytes()),
                    invocation_id: EntityId::derived("publication-invocation-v1", intent_id.to_string().as_bytes()),
                }),
                _ => None,
            }
        };
        let authority = match &plan {
            Some(plan) => {
                let (head, mut position) = self.task_admission_position(intent_id,
                    format!("publication/{intent_id}/dispatch"))?;
                position.operation_id = Some(intent_id);
                position.attempt_id = Some(plan.attempt_id);
                if let Some((parent, revision)) = publication_parent_authority(&self.ledger.conn.lock(), &plan.task)? {
                    ensure!(parent.task_revision == revision && parent.abort_request.is_none(),
                        "child publication authorization changed before T1 preparation");
                    position.reads.push(crate::authority::task_authority_position(&parent));
                    position.snapshot_tasks.push(parent);
                }
                self.reserve_admission(&head, position,
                    &serde_json::json!({"kind": "publication.arm", "plan": plan}))?
            },
            None => self.reserve_authority()?,
        };
        let outcome = authority.with_mutation(&self.ledger,
            || self.try_arm_publication(intent_id, plan.as_ref(), &authority),
            |error| {
                error.is::<rusqlite::Error>()
                    || error.is::<serde_json::Error>()
                    || error
                        .downcast_ref::<shenko_types::error::ShenkoError>()
                        .is_some_and(|error| {
                            matches!(error, shenko_types::error::ShenkoError::Storage(_))
                        })
            },
        )?;
        // The refusal owns its own admission. Release the first source
        // reservation before entering that boundary (Node → Store lock order).
        drop(authority);
        match outcome {
            PublicationArm::Armed(armed) => Ok(Some(armed)),
            PublicationArm::Idle => Ok(None),
            PublicationArm::Undispatchable { kind, reason } => {
                // No claim was committed, so this intent is still `ready` and
                // no dispatcher can ever have sent it: settling it describes
                // the intent, not an external effect.
                self.refuse_publication_detail(
                    intent_id,
                    serde_json::json!({
                        "kind": "publication_never_dispatched",
                        "reason_kind": kind,
                        "reason": reason,
                        "dispatched": false,
                        "effect_status": "none",
                    }),
                    false,
                )?;
                Ok(None)
            }
        }
    }

    fn try_arm_publication(
        &self,
        intent_id: EntityId,
        plan: Option<&PublicationSendPlan>,
        authority: &crate::authority::AuthorityReservation,
    ) -> Result<PublicationArm> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        authority.check(&tx, self.capabilities.incarnation, None)?;
        self.check_dispatch_owner(&tx)?;
        let (task, authoring_step, epoch) = match self.publication_admission(&tx, intent_id)? {
            PublicationAdmission::NotReady | PublicationAdmission::Deferred(_) => {
                return Ok(PublicationArm::Idle);
            }
            PublicationAdmission::Undispatchable { kind, reason } => {
                return Ok(PublicationArm::Undispatchable { kind, reason });
            }
            PublicationAdmission::Arm {
                task,
                authoring_step,
                epoch,
            } => (task, authoring_step, epoch),
        };
        let plan = plan.context("publication became ready after authority preparation; retry its exact plan")?;
        ensure!(serde_json::to_value(&task)? == serde_json::to_value(&plan.task)?
            && authoring_step == plan.authoring_step && epoch == plan.epoch,
            "publication changed after its immutable admission was prepared");
        let (armed, replayed) = self.arm_publication_tx(&tx, plan, authority)?;
        tx.commit()?;
        authority.materialized();
        Ok(if replayed { PublicationArm::Idle } else { PublicationArm::Armed(armed) })
    }

    fn arm_publication_tx(
        &self, tx: &Transaction<'_>, plan: &PublicationSendPlan,
        authority: &crate::authority::AuthorityReservation,
    ) -> Result<(ArmedPublication, bool)> {
        let intent_id = plan.intent_id;
        let dispatch = &plan.dispatch;
        let task = &plan.task;
        let authoring_step = plan.authoring_step;
        let epoch = plan.epoch;
        let mut record = self.publication_operation(intent_id, dispatch, authoring_step)?;
        let seq = self.ledger.allocate_seq(tx)?;
        let commit = CommitRef::new(self.ledger.ledger_id(), seq);
        record.prepared_commit = commit;
        let attempt_id = plan.attempt_id;
        let invocation_id = plan.invocation_id;
        let attempt = AttemptRecord {
            record_schema_version: 1,
            attempt_id,
            operation_id: intent_id,
            attempt_no: 1,
            invocation_id,
            worker_id: self.capabilities.incarnation,
            node_id: self.ledger.ledger_id(),
            epoch,
            implementation_ref: record.contract_ref.receipt_reader_ref.clone(),
            dispatch_stage: AttemptDispatchStage::Armed,
            armed_commit: commit,
            provider_handle: None,
            provider_idempotency: None,
            transport_ref: Some(record.resource_bindings_ref.clone()),
            started_at: None,
            last_observed_at: None,
            final_receipt_id: None,
        };
        let mut task = task.clone();
        task.state = TaskState::Running {
            checkpoint_ref: None,
            invocation_id,
            mode: RunMode::Run,
            epoch,
        };
        task.record_revision = task.record_revision.next();
        task.updated_commit = commit;
        task.memos.insert(
            "external:last_operation".into(),
            serde_json::json!({
                "operation_id": intent_id,
                "attempt_id": attempt_id,
            }),
        );
        tx.execute(
            "INSERT INTO operations(operation_id,record_revision,data,updated_commit_seq) VALUES(?1,?2,?3,?4)",
            params![
                intent_id.to_string(),
                record.record_revision.0 as i64,
                serde_json::to_string(&record)?,
                seq.0 as i64
            ],
        )?;
        tx.execute(
            "INSERT INTO attempts(attempt_id,operation_id,data,updated_commit_seq) VALUES(?1,?2,?3,?4)",
            params![
                attempt_id.to_string(),
                intent_id.to_string(),
                serde_json::to_string(&attempt)?,
                seq.0 as i64
            ],
        )?;
        tx.execute(
            "UPDATE tasks SET record_revision=?2,data=?3,updated_commit_seq=?4 WHERE task_id=?1",
            params![
                intent_id.to_string(),
                task.record_revision.0 as i64,
                serde_json::to_string(&task)?,
                seq.0 as i64
            ],
        )?;
        let claimed = tx.execute(
            "UPDATE subject_intents SET state='claimed',owner=?2,revision=revision+1,updated_seq=?3 WHERE intent_id=?1 AND state='ready'",
            params![
                intent_id.to_string(),
                self.capabilities.incarnation.to_string(),
                seq.0 as i64
            ],
        )?;
        ensure!(claimed == 1, "publication intent left the ready index inside T1");
        tx.execute(
            "INSERT INTO commit_log(ledger_id,seq,incarnation,entity_count) VALUES(?1,?2,?3,4)",
            params![
                commit.ledger_id.to_string(),
                seq.0 as i64,
                self.capabilities.incarnation.to_string()
            ],
        )?;
        let replayed = authority.record_admission(tx, commit)?;
        if replayed {
            tx.execute("UPDATE subject_intents SET state='unknown',owner=NULL WHERE intent_id=?1",
                [intent_id.to_string()])?;
        }
        Ok((ArmedPublication {
            operation_id: intent_id,
            attempt_id,
            task_id: intent_id,
            account: dispatch.account.clone(),
            armed_commit: commit,
        }, replayed))
    }

    /// Classify one publication intent from its committed facts.
    ///
    /// The admission is read inside the T1 transaction that acts on it, so a
    /// cancellation, a park or an epoch advance cannot be observed stale.
    fn publication_admission(
        &self,
        tx: &Transaction<'_>,
        intent_id: EntityId,
    ) -> Result<PublicationAdmission> {
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM subject_intents WHERE intent_id=?1 AND kind='publication'",
                [intent_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        if state.as_deref() != Some("ready") {
            return Ok(PublicationAdmission::NotReady);
        }
        // A `ready` intent that already owns an operation cannot come out of
        // T1 (claim and operation commit together). If some legacy or restored
        // record produced it, an armed attempt may exist: settling it as never
        // dispatched would be a false statement about an external effect, and
        // arming again would be a second send. Leave it untouched for
        // reconciliation instead.
        let owns_operation: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM operations WHERE operation_id=?1",
                [intent_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        if owns_operation.is_some() {
            return Ok(PublicationAdmission::Deferred(
                "a ready publication already owns an operation",
            ));
        }
        let data: String = tx.query_row(
            "SELECT data FROM tasks WHERE task_id=?1",
            [intent_id.to_string()],
            |row| row.get(0),
        )?;
        let task: TaskRecord = serde_json::from_str(&data)?;
        if let Some(abort) = &task.abort_request {
            return Ok(PublicationAdmission::Undispatchable {
                kind: "cancelled",
                reason: format!("publication was cancelled before T1: {}", abort.reason),
            });
        }
        if task.is_terminal() {
            return Ok(PublicationAdmission::Undispatchable {
                kind: "task_terminal",
                reason: "publication task is already terminal".into(),
            });
        }
        match &task.dispatch_eligibility {
            DispatchEligibility::Ready => {}
            DispatchEligibility::Blocked { reason_ref } => {
                return Ok(PublicationAdmission::Undispatchable {
                    kind: "blocked",
                    reason: format!("publication dispatch is blocked: {reason_ref}"),
                });
            }
            DispatchEligibility::Parked { reason_ref, .. } => {
                return Ok(PublicationAdmission::Undispatchable {
                    kind: "parked",
                    reason: format!("publication dispatch is parked: {reason_ref}"),
                });
            }
        }
        if task.memos.contains_key("native_settlement_only") {
            return Ok(PublicationAdmission::Undispatchable {
                kind: "settlement_invocation",
                reason: "a settlement-only invocation never arms an external send".into(),
            });
        }
        let authoring_step = task
            .created_by_step_id
            .context("publication task has no authoring step")?;
        let step: SubjectStep = {
            let data: String = tx.query_row(
                "SELECT data FROM subject_steps WHERE step_id=?1",
                [authoring_step.to_string()],
                |row| row.get(0),
            )?;
            serde_json::from_str(&data)?
        };
        let head: SubjectBranchHead = {
            let data: String = tx.query_row(
                "SELECT data FROM subject_branch_heads WHERE agent_id=?1",
                [task.agent_id.to_string()],
                |row| row.get(0),
            )?;
            serde_json::from_str(&data)?
        };
        if head.mode != SubjectMode::Active {
            return Ok(PublicationAdmission::Deferred("subject is not active"));
        }
        if step.branch_id != head.branch_id {
            return Ok(PublicationAdmission::Deferred("publication belongs to a retained parent branch"));
        }
        if let Some((parent, revision)) = publication_parent_authority(tx, &task)?
            && (parent.agent_id != task.agent_id || parent.task_revision != revision
                || parent.abort_request.is_some()
                || !crate::child::task_in_current_branch(tx, &parent, &head)?)
        {
            return Ok(PublicationAdmission::Undispatchable { kind: "child_authority_revoked",
                reason: "the child task's original publication authority was cancelled or replaced".into() });
        }
        if head.controller_epoch != step.controller_epoch {
            return Ok(PublicationAdmission::Undispatchable {
                kind: "authority_superseded",
                reason: format!(
                    "controller epoch advanced from {:?} to {:?} after this step committed",
                    step.controller_epoch, head.controller_epoch
                ),
            });
        }
        let listening = listening_conversations(tx, task.agent_id, EntityId(head.branch_id.0))?;
        if !listening.is_empty() {
            let payload: String = tx.query_row("SELECT payload FROM subject_intents WHERE intent_id=?1", [intent_id.to_string()], |row| row.get(0))?;
            let publication: PublicationIntent = serde_json::from_str(&payload)?;
            let t = &publication.target;
            for policy in listening {
                if let shenko_types::subject::PolicyKind::Participation { spec, target } = policy.kind
                    && target.channel == t.channel && (t.account.is_empty() || target.account == t.account)
                    && target.tenant == t.tenant && target.kind == t.kind && target.id == t.id {
                    return Ok(PublicationAdmission::Undispatchable { kind: "listening", reason: format!("这个会话之前约好了只听不说（依据消息 {}，记录 {}）", spec.event_id, policy.intent_id) });
                }
            }
        }
        Ok(PublicationAdmission::Arm {
            task,
            authoring_step,
            epoch: head.controller_epoch,
        })
    }

    /// E1: the provider answered. The receipt is the evidence.
    pub fn record_publication_receipt(
        &self,
        armed: &ArmedPublication,
        receipt: &ChannelReceipt,
    ) -> Result<()> {
        let (outcome, effect, level) = if receipt.accepted {
            (OperationOutcome::Succeeded, EffectStatus::Complete, ObservationLevel::ProviderAccepted)
        } else {
            // A refusal proves the request reached the transport, never acceptance.
            (OperationOutcome::Failed, EffectStatus::None, ObservationLevel::TransportWritten)
        };
        self.record_publication_evidence(armed, receipt, Some(level), Some(outcome), effect)
    }

    /// An armed adapter can refuse before sending. No provider observation
    /// can be inferred from a locally constructed error receipt.
    pub fn record_publication_refusal(&self, armed: &ArmedPublication, detail: &str) -> Result<()> {
        self.record_publication_evidence(
            armed,
            &ChannelReceipt {
                status: "rejected".into(),
                retcode: -1,
                accepted: false,
                provider_message_id: None,
                detail: (!detail.trim().is_empty()).then(|| detail.to_string()),
                raw: serde_json::json!({"error": detail}),
                observed_at: chrono::Utc::now(),
            },
            None,
            Some(OperationOutcome::Failed),
            EffectStatus::None,
        )
    }

    /// E1: the answer is missing or inconclusive. Preserve any provider
    /// evidence in the sealed receipt without asserting an observation level.
    ///
    /// The operation stays reconciling. Nothing is resent automatically: the
    /// subject or a delegated worker decides after looking at the platform.
    pub fn record_publication_unknown(
        &self,
        armed: &ArmedPublication,
        detail: &str,
        response: Option<Box<UnknownChannelResponse>>,
    ) -> Result<()> {
        let (provider_message_id, raw) = match response {
            Some(response) => {
                let mut raw = serde_json::json!({
                    "detail": detail,
                    "http_status": response.http_status,
                });
                raw["response"] = response.raw;
                (response.provider_message_id, raw)
            }
            None => (None, serde_json::json!({ "transport_error": detail })),
        };
        self.record_publication_evidence(
            armed,
            &ChannelReceipt {
                status: "unknown".to_string(),
                retcode: -1,
                provider_message_id,
                detail: (!detail.trim().is_empty()).then(|| detail.to_string()),
                raw,
                observed_at: chrono::Utc::now(),
                accepted: false,
            },
            None,
            None,
            EffectStatus::Unknown,
        )
    }

    /// 没有已安装通道能够承接的 publication 的持久证据。
    /// Store 结算与模型行为验收共用此函数，避免评测文字与主体读取的事实漂移。
    pub fn publication_refusal_evidence(reason: &str) -> serde_json::Value {
        serde_json::json!({
            "kind": "publication_refused",
            "reason": reason,
            "dispatched": false,
            "effect_status": "none",
        })
    }

    /// 主体为被拒绝 publication 读取的完整 tool-result fact。
    /// 内层 detail 同时是封存的 outcome 对象。
    pub fn publication_refusal_fact(detail: &serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "kind": "publication_refused",
            "dispatched": false,
            "detail": detail,
        })
    }

    /// 拒绝没有已安装通道承接的 publication。
    ///
    /// 此路径确认没有派发：效果为 `none`，失败持久化。intent 保持 blocked
    /// 可见，不再于 ready 索引里空转，运行时继续执行。legacy/恢复出来的
    /// `ready` 行若已经拥有 operation，则 strict 调用返回错误并保留原状：
    /// 在完成对账前，其外部效果仍为 Unknown，与 T1 admission 的判断一致。
    pub fn refuse_publication(&self, intent_id: EntityId, reason: &str) -> Result<()> {
        self.refuse_publication_detail(
            intent_id,
            Self::publication_refusal_evidence(reason),
            true,
        )?;
        Ok(())
    }

    /// Settle one publication that was never dispatched.
    ///
    /// `strict` is the caller's contract, not a tuning knob: the plugin
    /// refusal path requires the intent to still be `ready`, because a caller
    /// that lost a race must not overwrite another dispatcher's claim. An
    /// admission that read committed facts saying "never dispatch" passes
    /// `false`: a claim committed in between is left alone and answers
    /// `false`.
    fn refuse_publication_detail(
        &self,
        intent_id: EntityId,
        detail: serde_json::Value,
        strict: bool,
    ) -> Result<bool> {
        let revision = {
            let conn = self.ledger.conn.lock();
            let row: Option<(String, u64, bool)> = conn.query_row(
                "SELECT state,revision,EXISTS(
                     SELECT 1 FROM operations WHERE operation_id=subject_intents.intent_id
                 ) FROM subject_intents WHERE intent_id=?1 AND kind='publication'",
                [intent_id.to_string()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).optional()?;
            let Some((state, revision, owns_operation)) = row else { ensure!(!strict, "publication missing"); return Ok(false); };
            if state != "ready" { ensure!(!strict, "publication is not ready: {state}"); return Ok(false); }
            // `ready + operation` 是 legacy/恢复形态，不能证明消息没有发出。
            // 在对账前保留原状，不写入错误的 `dispatched=false` 结论；strict
            // 调用必须显式失败，不能把“未拒绝”误报成“已拒绝”。
            if owns_operation {
                ensure!(
                    !strict,
                    "publication already owns an operation; reconcile before refusing it as never dispatched"
                );
                return Ok(false);
            }
            let task = crate::child::read_task(&conn, intent_id)?.context("publication task missing")?;
            let head_data: String = conn.query_row("SELECT data FROM subject_branch_heads WHERE agent_id=?1",
                [task.agent_id.to_string()], |row| row.get(0))?;
            let head: shenko_types::subject::SubjectBranchHead = serde_json::from_str(&head_data)?;
            if !crate::child::task_in_current_branch(&conn, &task, &head)? { return Ok(false); }
            revision
        };
        let object = self
            .cas
            .seal_object(
                &serde_json::to_vec(&detail)?,
                "application/json",
                "channel_publication_outcomes",
                "json",
                1,
            )?
            .object;
        let (head, mut position) = self.task_admission_position(intent_id,
            format!("publication/{intent_id}/refuse/{revision}"))?;
        if position.expected_tasks.first().is_some_and(|task| task.is_terminal()) {
            position.reads.append(&mut position.aliases);
        }
        position.aliases.push(format!("intent/{intent_id}/revision/{revision}"));
        let authority = self.reserve_admission(&head, position, &serde_json::json!({
            "kind":"publication.refuse", "intent_id":intent_id, "revision":revision, "detail_ref":object,
        }))?;
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                authority.check(&tx, self.capabilities.incarnation, None)?;
                self.check_dispatch_owner(&tx)?;
                let Some((state, owns_operation)) = tx
                    .query_row(
                        "SELECT state,EXISTS(
                         SELECT 1 FROM operations WHERE operation_id=subject_intents.intent_id
                         ) FROM subject_intents WHERE intent_id=?1 AND kind='publication'",
                        [intent_id.to_string()],
                        |row| Ok((row.get::<_, Option<String>>(0)?, row.get(1)?)),
                    )
                    .optional()?
                else {
                    ensure!(!strict, "publication missing");
                    tx.commit()?;
                    return Ok(false);
                };
                if state.as_deref() != Some("ready") {
                    ensure!(!strict, "publication is not ready: {state:?}");
                    tx.commit()?;
                    return Ok(false);
                }
                // 写事务内再次检查：legacy/恢复 operation 可能在初读后出现。
                if owns_operation {
                    ensure!(
                        !strict,
                        "publication already owns an operation; reconcile before refusing it as never dispatched"
                    );
                    tx.commit()?;
                    return Ok(false);
                }
                let current_revision: u64 = tx.query_row("SELECT revision FROM subject_intents WHERE intent_id=?1",
                    [intent_id.to_string()], |row| row.get(0))?;
                ensure!(current_revision == revision, "publication changed after refusal was chosen");
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                tx.execute(
                    "UPDATE subject_intents SET state='blocked',owner=?2,revision=revision+1,updated_seq=?3,result_ref=?4
                     WHERE intent_id=?1 AND state='ready'",
                    params![
                        intent_id.to_string(),
                        self.capabilities.incarnation.to_string(),
                        seq.0 as i64,
                        object.locator.clone(),
                    ],
                )?;
                // The subject reads the reason in its own history: without
                // this fact a refused reply showed only as an unexplained
                // status, and the reason lived only in the operator's view.
                self.append_intent_result_fact(
                    &tx,
                    intent_id,
                    EntityId::new(),
                    &Self::publication_refusal_fact(&detail),
                )?;
                let task: Option<String> = tx
                    .query_row(
                        "SELECT data FROM tasks WHERE task_id=?1",
                        [intent_id.to_string()],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(data) = task {
                    let mut task: shenko_types::task::TaskRecord = serde_json::from_str(&data)?;
                    // A publication that never armed has no send to fence and no
                    // abort handler of its own: the settlement is the only writer
                    // that can retire its lifetime, cancelled or not.
                    if !task.is_terminal() {
                        task.state = shenko_types::task::TaskState::Terminal {
                            outcome_ref: object.clone(),
                        };
                        task.record_revision = task.record_revision.next();
                        task.updated_commit = commit;
                        task.terminal_at = Some(chrono::Utc::now());
                        tx.execute(
                            "UPDATE tasks SET record_revision=?2,data=?3,updated_commit_seq=?4 WHERE task_id=?1",
                            params![
                                intent_id.to_string(),
                                task.record_revision.0 as i64,
                                serde_json::to_string(&task)?,
                                seq.0 as i64,
                            ],
                        )?;
                    }
                }
                authority.record_admission(&tx, commit)?;
                self.intent_log(&tx, commit)?;
                tx.commit()?;
                authority.materialized();
                Ok(true)
            },
            |error| {
                error.is::<rusqlite::Error>()
                    || error
                        .downcast_ref::<shenko_types::error::ShenkoError>()
                        .is_some_and(|error| matches!(error, shenko_types::error::ShenkoError::Storage(_)))
            },
        )
    }

    fn publication_operation(
        &self,
        operation_id: EntityId,
        dispatch: &ChannelDispatch,
        authoring_step: EntityId,
    ) -> Result<OperationRecord> {
        let input = self.seal_channel_json(
            "channel_publication_input",
            &serde_json::json!({
                "channel": dispatch.channel,
                "action": dispatch.action,
                "platform_action": dispatch.platform_action,
                "params": dispatch.params,
                "account": dispatch.account,
                "tenant": dispatch.tenant,
                "conversation": dispatch.conversation,
            }),
        )?;
        let bindings = self.seal_channel_json(
            "channel_publication_bindings",
            &serde_json::to_value(ResourceBindings {
                provider: dispatch.channel.clone(),
                account_identity: dispatch.account.clone(),
                runtime_node: "local".to_string(),
                mount_generation: 0,
                capability_level: dispatch.platform_action.clone(),
                extra: serde_json::json!({
                    "tenant": dispatch.tenant,
                    "conversation": dispatch.conversation,
                }),
            })?,
        )?;
        let acceptance = self.seal_channel_json(
            "channel_publication_predicates",
            &serde_json::json!({
                "predicate": dispatch.acceptance_predicate,
                "channel": dispatch.channel,
            }),
        )?;
        let retry = self.seal_channel_json(
            "channel_publication_predicates",
            &serde_json::json!({
                "max_attempts": 1,
                "on_timeout": "reconcile",
                "blind_resend": false,
            }),
        )?;
        Ok(OperationRecord {
            record_schema_version: 1,
            operation_id,
            record_revision: RecordRevision(0),
            task_id: operation_id,
            logical_key: format!(
                "channel.{}:{}:{}",
                dispatch.channel, dispatch.platform_action, operation_id
            ),
            operation_name: format!("channel.{}.{}", dispatch.channel, dispatch.platform_action),
            input_schema_version: 1,
            output_schema_version: 1,
            final_input_ref: input.clone(),
            input_digest: input.digest.clone(),
            contract_ref: OperationContractRef {
                plugin_id: EntityId::nil(),
                artifact_digest: dispatch.contract_digest.clone(),
                contract_digest: dispatch.contract_digest.clone(),
                receipt_reader_ref: VersionedRef {
                    artifact: ArtifactRef {
                        digest: dispatch.contract_digest.clone(),
                        locator: format!("channel:{}", dispatch.channel),
                    },
                    symbol: "ChannelReceipt".to_string(),
                    schema: SchemaRef {
                        name: "channel_receipt".to_string(),
                        major: 1,
                        digest: Digest::blake3(b"channel_receipt"),
                    },
                },
            },
            resource_bindings_ref: bindings,
            authority_ref: AuthorityRef {
                delegation_id: operation_id,
                delegation_revision: RecordRevision(0),
                decision_ref: authoring_step,
            },
            acceptance_predicate_ref: acceptance,
            retry_contract_ref: retry,
            checkpoint_scope_ref: None,
            state: OperationState::InFlight,
            outcome: None,
            outcome_conflict: false,
            effect_status: EffectStatus::Unknown,
            retry_of: None,
            compensates: None,
            possible_duplicate_of: vec![],
            prepared_commit: CommitRef::new(self.ledger.ledger_id(), LedgerSeq::ZERO),
            evidence_through: None,
        })
    }

    /// What the subject reads after its action: the outcome and the answer of
    /// the platform in its own words. The records keep the digests.
    fn publication_receipt_fact(&self, operation: &OperationRecord, evidence: &shenko_types::evidence::EvidenceReceipt)
        -> Result<serde_json::Value>
    {
        let mut answer: serde_json::Value = serde_json::from_slice(&self.cas.read_object(&evidence.raw_ref.digest)?)?;
        if let Some(raw) = answer.get_mut("raw") && raw.to_string().len() > MAX_PLATFORM_ANSWER_BYTES {
            *raw = serde_json::json!({"omitted": "longer than this fact shows", "raw_ref": evidence.raw_ref.digest});
        }
        Ok(serde_json::json!({"kind":"publication_receipt", "operation_id":operation.operation_id,
            "operation_name":operation.operation_name, "outcome":operation.outcome,
            "effect_status":operation.effect_status, "receipt_id":evidence.receipt_id, "answer":answer}))
    }

    fn record_publication_evidence(
        &self,
        armed: &ArmedPublication,
        receipt: &ChannelReceipt,
        observation_level: Option<ObservationLevel>,
        outcome: Option<OperationOutcome>,
        effect: EffectStatus,
    ) -> Result<()> {
        let attempt = self.external_operation_attempt(armed.operation_id)?;
        let raw = self.seal_channel_json(
            "channel_publication_receipts",
            &serde_json::to_value(receipt)?,
        )?;
        let evidence = shenko_types::evidence::EvidenceReceipt {
            record_schema_version: 1,
            receipt_id: EntityId::new(),
            operation_id: Some(armed.operation_id),
            attempt_id: Some(attempt.attempt_id),
            source_id: armed.account.clone(),
            source_instance_id: armed.account.clone(),
            source_event_key: None,
            producer_epoch: Some(attempt.epoch.0),
            producer_schema_version: Some("channel_receipt".to_string()),
            raw_ref: raw,
            decoder_ref: Some(attempt.implementation_ref.clone()),
            decode_status: shenko_types::evidence::DecodeStatus::Decoded,
            observation_level,
            normalized_ref: None,
            observed_at: Some(receipt.observed_at),
            received_commit: armed.armed_commit,
        };
        self.record_external_evidence(armed.operation_id, armed.attempt_id, evidence, outcome, effect)?;
        Ok(())
    }

    fn seal_channel_json(
        &self,
        namespace: &str,
        value: &serde_json::Value,
    ) -> Result<ObjectRef> {
        Ok(self
            .cas
            .seal_object(
                &serde_json::to_vec(value)?,
                "application/json",
                namespace,
                "json",
                1,
            )?
            .object)
    }

    fn read_verified_channel_json(&self, reference: &ObjectRef) -> Result<serde_json::Value> {
        let bytes = self.cas.read_object(&reference.digest)?;
        ensure!(
            bytes.len() as u64 == reference.bytes
                && Digest::blake3(&bytes) == reference.digest,
            "sealed channel evidence closure mismatch"
        );
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Read a bounded cursor page of `Reconciling / Unknown` external channel
    /// publication operations for `channel` along with any sealed
    /// `UnknownChannelResponse` payloads preserved in their `evidence_receipts`.
    ///
    /// Strictly read-only: never mutates operations, attempts, receipts or CAS.
    pub fn reconciling_channel_publications(
        &self,
        channel: &str,
        after: Option<ReconcilingChannelCursor>,
        limit: usize,
    ) -> Result<ReconcilingChannelPublicationPage> {
        ensure!(!channel.is_empty(), "channel id must not be empty");
        ensure!(limit > 0 && limit <= 256, "reconciling page limit must be 1..=256");
        let prefix = format!("channel.{channel}.");
        let after_seq = after.map(|c| i64::try_from(c.updated_commit_seq)).transpose()?;
        let after_id = after.map(|c| c.operation_id.to_string());
        struct SnapshotRow {
            op_id_str: String,
            op_data: String,
            updated_seq: i64,
            attempts: Vec<String>,
            receipts: Vec<String>,
        }
        // Read operations, attempts, and evidence_receipts in one consistent
        // SQLite snapshot so `record_revision` and the full evidence inventory
        // match the exact same point in time for later CAS validation.
        let (rows, next_cursor) = {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let op_rows: Vec<(String, String, i64)> = {
                let mut stmt = tx.prepare(
                    "SELECT operation_id, data, updated_commit_seq
                     FROM operations
                     WHERE json_extract(data,'$.state')='reconciling'
                       AND json_extract(data,'$.effect_status')='unknown'
                       AND json_extract(data,'$.outcome') IS NULL
                       AND COALESCE(json_extract(data,'$.outcome_conflict'),0)=0
                       AND substr(json_extract(data,'$.operation_name'), 1, length(?1))=?1
                       AND (?2 IS NULL OR updated_commit_seq > ?2 OR (updated_commit_seq = ?2 AND operation_id > ?3))
                     ORDER BY updated_commit_seq, operation_id
                     LIMIT ?4",
                )?;
                stmt.query_map(
                    params![prefix, after_seq, after_id, i64::try_from(limit)?],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let next_cursor = if op_rows.len() == limit {
                op_rows
                    .last()
                    .map(|(id, _, seq)| -> Result<ReconcilingChannelCursor> {
                        Ok(ReconcilingChannelCursor {
                            updated_commit_seq: u64::try_from(*seq)?,
                            operation_id: id.parse()?,
                        })
                    })
                    .transpose()?
            } else {
                None
            };
            let mut att_stmt =
                tx.prepare("SELECT data FROM attempts WHERE operation_id=?1 ORDER BY rowid")?;
            let mut rec_stmt = tx.prepare(
                "SELECT data FROM evidence_receipts WHERE operation_id=?1 ORDER BY rowid",
            )?;
            let mut snapshot = Vec::with_capacity(op_rows.len());
            for (op_id_str, op_data, updated_seq) in op_rows {
                let attempts = att_stmt
                    .query_map([&op_id_str], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let receipts = rec_stmt
                    .query_map([&op_id_str], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                snapshot.push(SnapshotRow {
                    op_id_str,
                    op_data,
                    updated_seq,
                    attempts,
                    receipts,
                });
            }
            drop(att_stmt);
            drop(rec_stmt);
            tx.commit()?;
            (snapshot, next_cursor)
        };
        let expected_locator = format!("channel:{channel}");
        let mut results = Vec::new();
        for row in rows {
            let SnapshotRow {
                op_id_str,
                op_data,
                updated_seq,
                attempts: attempt_rows,
                receipts: receipt_rows,
            } = row;
            let Ok(operation) = serde_json::from_str::<OperationRecord>(&op_data) else {
                continue;
            };
            if operation.state != OperationState::Reconciling
                || operation.effect_status != EffectStatus::Unknown
                || operation.outcome.is_some()
                || operation.outcome_conflict
                || operation.contract_ref.receipt_reader_ref.artifact.locator != expected_locator
            {
                continue;
            }
            let Ok(input) = self.read_verified_channel_json(&operation.final_input_ref) else {
                continue;
            };
            if input.get("channel").and_then(serde_json::Value::as_str) != Some(channel) {
                continue;
            }
            let Ok(action) = input
                .get("action")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing channel action"))
                .and_then(|v| Ok(serde_json::from_value::<shenko_types::channel::ChannelAction>(v)?))
            else {
                continue;
            };
            let Some(platform_action) = input
                .get("platform_action")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
            else {
                continue;
            };
            let Some(account) = input
                .get("account")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
            else {
                continue;
            };
            let Ok(attempts) = attempt_rows
                .into_iter()
                .map(|d| serde_json::from_str::<AttemptRecord>(&d))
                .collect::<serde_json::Result<Vec<_>>>()
            else {
                continue;
            };
            let Ok([attempt]) = <[AttemptRecord; 1]>::try_from(attempts) else {
                continue;
            };
            if attempt.dispatch_stage == AttemptDispatchStage::Ended {
                continue;
            }
            let Ok(all_receipts) = receipt_rows
                .into_iter()
                .map(|d| serde_json::from_str::<shenko_types::evidence::EvidenceReceipt>(&d))
                .collect::<serde_json::Result<Vec<_>>>()
            else {
                continue;
            };
            let mut unknown_receipts = Vec::new();
            let mut ambiguous = false;
            for receipt in &all_receipts {
                if receipt.producer_schema_version.as_deref() != Some("channel_receipt") {
                    ambiguous = true;
                    break;
                }
                if receipt.attempt_id != Some(attempt.attempt_id) {
                    ambiguous = true;
                    break;
                }
                let Ok(value) = self.read_verified_channel_json(&receipt.raw_ref) else {
                    ambiguous = true;
                    break;
                };
                let Ok(channel_receipt) = serde_json::from_value::<ChannelReceipt>(value) else {
                    ambiguous = true;
                    break;
                };
                if channel_receipt.status != "unknown"
                    || channel_receipt.accepted
                    || receipt.observation_level.is_some()
                    || channel_receipt.provider_message_id.is_some()
                {
                    ambiguous = true;
                    break;
                }
                let Some(http_status) = channel_receipt
                    .raw
                    .get("http_status")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|s| u16::try_from(s).ok())
                else {
                    ambiguous = true;
                    break;
                };
                let Some(response_body) = channel_receipt.raw.get("response").cloned() else {
                    ambiguous = true;
                    break;
                };
                let observed_at = channel_receipt.observed_at;
                unknown_receipts.push(SealedUnknownChannelReceipt {
                    receipt: receipt.clone(),
                    response: UnknownChannelResponse {
                        http_status,
                        provider_message_id: channel_receipt.provider_message_id,
                        raw: response_body,
                    },
                    observed_at,
                });
            }
            if ambiguous || unknown_receipts.is_empty() {
                continue;
            }
            let cursor = ReconcilingChannelCursor {
                updated_commit_seq: u64::try_from(updated_seq)?,
                operation_id: op_id_str.parse()?,
            };
            results.push(ReconcilingChannelPublication {
                operation,
                attempt,
                all_receipts,
                channel: channel.to_string(),
                action,
                platform_action,
                account,
                unknown_receipts,
                cursor,
            });
        }
        Ok(ReconcilingChannelPublicationPage {
            items: results,
            next_cursor,
        })
    }

    /// Append a deterministic E1 refusal receipt derived from re-evaluating an
    /// already-sealed inconclusive channel response, atomically fenced against
    /// the scanned operation revision and evidence inventory.
    ///
    /// The original `EvidenceReceipt` and its CAS payload are preserved
    /// untouched. Appending this receipt transitions the operation to
    /// `Resolved / Failed / EffectStatus::None` and closes any associated
    /// `reconciliation_cases` in the same E1 transaction. Returns `Ok(true)` if
    /// this call newly settled the operation, or `Ok(false)` if the operation
    /// or its evidence changed after scanning (caller should re-scan).
    pub fn record_publication_reevaluated_refusal(
        &self,
        candidate: &ReconcilingChannelPublication,
        original_receipt: &shenko_types::evidence::EvidenceReceipt,
        refusal_receipt: &ChannelReceipt,
    ) -> Result<bool> {
        ensure!(
            !refusal_receipt.accepted && refusal_receipt.provider_message_id.is_none(),
            "reevaluated refusal receipt must be unaccepted with no provider message id"
        );
        let operation_id = candidate.operation.operation_id;
        let attempt_id = candidate.attempt.attempt_id;
        if candidate.operation.state != OperationState::Reconciling
            || candidate.operation.effect_status != EffectStatus::Unknown
            || candidate.operation.outcome.is_some()
            || candidate.operation.outcome_conflict
            || candidate.attempt.dispatch_stage == AttemptDispatchStage::Ended
        {
            return Ok(false);
        }
        let raw = self.seal_channel_json(
            "channel_publication_receipts",
            &serde_json::to_value(refusal_receipt)?,
        )?;
        let receipt_id = EntityId::derived(
            "shenko.channel.reevaluated_refusal.v1",
            format!(
                "{operation_id}:{attempt_id}:{}:{}",
                original_receipt.receipt_id, refusal_receipt.retcode
            )
            .as_bytes(),
        );
        let evidence = shenko_types::evidence::EvidenceReceipt {
            record_schema_version: 1,
            receipt_id,
            operation_id: Some(operation_id),
            attempt_id: Some(attempt_id),
            source_id: original_receipt.source_id.clone(),
            source_instance_id: original_receipt.source_instance_id.clone(),
            source_event_key: Some(format!(
                "reevaluate-unknown-refusal:{}",
                original_receipt.receipt_id
            )),
            producer_epoch: Some(candidate.attempt.epoch.0),
            producer_schema_version: Some("channel_receipt".to_string()),
            raw_ref: raw,
            decoder_ref: Some(candidate.attempt.implementation_ref.clone()),
            decode_status: shenko_types::evidence::DecodeStatus::Decoded,
            observation_level: Some(ObservationLevel::TransportWritten),
            normalized_ref: None,
            observed_at: Some(refusal_receipt.observed_at),
            received_commit: candidate.attempt.armed_commit,
        };
        // Atomically verify inside the IMMEDIATE E1 transaction that the
        // operation's `record_revision`, attempt, and complete receipt
        // inventory for this source have not changed since scanning. Any late
        // receipt (e.g. carrying a provider_message_id) causes `Ok(None)`.
        let own_receipts: Vec<_> = candidate
            .all_receipts
            .iter()
            .filter(|r| r.operation_id == Some(operation_id) && r.attempt_id == Some(attempt_id))
            .cloned()
            .collect();
        let own_source = crate::external::ExternalEvidenceSource {
            operation: candidate.operation.clone(),
            attempt: candidate.attempt.clone(),
            receipts: own_receipts,
        };
        let scope = crate::external::ExternalReceiptScope {
            operation_id,
            source_id: &original_receipt.source_id,
        };
        let fold = crate::external::ExternalEvidenceFold {
            expected_revision: candidate.operation.record_revision,
            terminal_content_conflict: false,
            source_operation: None,
            source_reads: std::slice::from_ref(&own_source),
            receipt_scopes: std::slice::from_ref(&scope),
        };
        let Some(settled) = self.record_external_evidence_if_current(
            operation_id,
            attempt_id,
            evidence,
            Some(OperationOutcome::Failed),
            EffectStatus::None,
            fold,
        )?
        else {
            return Ok(false);
        };
        Ok(settled.state == OperationState::Resolved
            && settled.outcome == Some(OperationOutcome::Failed)
            && settled.effect_status == EffectStatus::None
            && settled.record_revision > candidate.operation.record_revision)
    }

    /// E1 remains append-only and independent. A CURRENT dispatcher derives T2
    /// progress from it; a late callback itself does not advance the task.
    ///
    /// A process restart is local loss-of-control evidence, NOT proof that the
    /// remote send stopped or failed: an armed operation that lost its owner
    /// becomes `unknown`, and it stays unknown until a receipt or a
    /// reconciliation settles it.
    pub fn reconcile_subject_publications(&self) -> Result<()> {
        self.reconcile_subject_publications_batch().map(|_| ())
    }

    /// Reconcile one bounded batch (up to 32 rows ordered by `updated_seq`) of
    /// `subject_intents` publication rows against their E1 `operations` state,
    /// returning the `EntityId`s whose `subject_intents` rows were updated.
    pub fn reconcile_subject_publications_batch(&self) -> Result<Vec<EntityId>> {
        let mut outcomes = std::collections::HashMap::new();
        let changed = {
                let conn = self.ledger.conn.lock();
            // `acknowledged` belongs here: a subject that accepted this
            // unknown effect still settles it the moment definite evidence
            // arrives, and the case it acknowledged turns `resolved` with
            // it. It is never re-armed and never silently resent.
            let mut statement = conn.prepare("SELECT i.intent_id FROM subject_intents i JOIN operations o ON o.operation_id=i.intent_id JOIN subject_steps s ON s.step_id=i.step_id JOIN subject_branch_heads h ON h.agent_id=i.agent_id AND h.branch_id=s.branch_id WHERE i.kind='publication' AND i.state IN ('claimed','unknown','acknowledged') AND (i.result_ref IS NULL OR i.result_ref!=o.data) AND (json_extract(o.data,'$.state') IN ('resolved','reconciling') OR (i.state='unknown' AND i.owner IS NULL)) ORDER BY i.updated_seq LIMIT 32")?;
                    statement
                .query_map([], |row| row.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?
                };
        for id in changed {
            let (state, owner): (String, Option<String>) = {
                let conn = self.ledger.conn.lock();
                conn.query_row(
                    "SELECT state,owner FROM subject_intents WHERE intent_id=?1",
                    [&id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                                    )?
                                };
            if !matches!(state.as_str(), "claimed" | "unknown" | "acknowledged") {
                continue;
                }
            let intent_id: EntityId = id.parse()?;
            if let Some(mut operation) = self.get_operation(intent_id)? {
                if state == "unknown"
                    && owner.is_none()
                    && operation.state == OperationState::InFlight
                {
                    let attempt = self.external_operation_attempt(intent_id)?;
                    let raw = self.cas.seal_object(br#"{"observation":"dispatcher restarted; armed send outcome unknown","provider_stop_proven":false}"#,"application/json","recovery_evidence","json",1)?.object;
                    let evidence = shenko_types::evidence::EvidenceReceipt {
                        record_schema_version: 1,
                        receipt_id: EntityId::new(),
                        operation_id: Some(intent_id),
                        attempt_id: Some(attempt.attempt_id),
                        source_id: "subject-dispatch-recovery".into(),
                        source_instance_id: self.capabilities.incarnation.to_string(),
                        source_event_key: None,
                        producer_epoch: None,
                        producer_schema_version: Some("1".into()),
                        raw_ref: raw,
                        decoder_ref: None,
                        decode_status: shenko_types::evidence::DecodeStatus::Decoded,
                        observation_level: None,
                        normalized_ref: None,
                        observed_at: Some(chrono::Utc::now()),
                        received_commit: attempt.armed_commit,
                    };
                    operation = self.record_external_evidence(
                            intent_id,
                        attempt.attempt_id,
                        evidence,
                        None,
                        EffectStatus::Unknown,
                    )?;
                }
                if operation.state == OperationState::Resolved {
                    let bytes = serde_json::to_vec(&operation)?;
                                let object = self
                                    .cas
                                    .seal_object(
                            &bytes,
                                        "application/json",
                            "publication_outcomes",
                                        "OperationRecord",
                                        1,
                                    )?
                                    .object;
                    outcomes.insert(intent_id, (operation.record_revision, object));
                }
                            }
                        }
        let proposed: Vec<(String, String, u64)> = {
            let conn = self.ledger.conn.lock();
            let mut statement = conn.prepare("SELECT i.intent_id,o.data,i.revision FROM subject_intents i
                JOIN operations o ON o.operation_id=i.intent_id
                JOIN subject_steps s ON s.step_id=i.step_id
                JOIN subject_branch_heads h ON h.agent_id=i.agent_id AND h.branch_id=s.branch_id
                WHERE i.kind='publication' AND i.state IN ('claimed','unknown','acknowledged')
                  AND (json_extract(o.data,'$.state')='resolved' OR (json_extract(o.data,'$.state')='reconciling' AND i.state IN ('claimed','unknown')))
                  AND (i.result_ref IS NULL OR i.result_ref!=o.data) ORDER BY i.updated_seq LIMIT 32")?;
            statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let proposed = proposed.into_iter().filter_map(|row| {
            let operation = match serde_json::from_str::<OperationRecord>(&row.1) {
                Ok(operation) => operation, Err(error) => return Some(Err(anyhow::Error::from(error))),
            };
            if operation.state == OperationState::Resolved
                && !outcomes.get(&operation.operation_id).is_some_and(|(revision, _)| *revision == operation.record_revision)
            { None } else { Some(Ok(row)) }
        }).collect::<Result<Vec<_>>>()?;
        if proposed.is_empty() { return Ok(Vec::new()); }
        let key = shenko_types::object::Digest::blake3(&serde_json::to_vec(&proposed)?);
        let mut position = crate::authority::AdmissionPosition { key: format!("publication/settlement/{key}"), ..Default::default() };
        let mut subject = None;
        for (id, data, revision) in &proposed {
            let task_id: EntityId = id.parse()?;
            let operation: OperationRecord = serde_json::from_str(data)?;
            let (head, mut dependency) = self.task_admission_position(task_id, String::new())?;
            if subject.as_ref().is_some_and(|prior: &shenko_types::subject::SubjectBranchHead| prior.agent_id != head.agent_id) {
                anyhow::bail!("publication settlement spans different subjects");
            }
            subject = Some(head);
            let changes_task = operation.state == OperationState::Resolved
                && dependency.expected_tasks.first().is_some_and(|task| !task.is_terminal() && task.abort_request.is_none());
            if !changes_task { dependency.reads.append(&mut dependency.aliases); }
            position.aliases.extend(dependency.aliases);
            position.aliases.push(format!("intent/{id}/revision/{revision}"));
            position.reads.extend(dependency.reads);
            for task in dependency.expected_tasks {
                if !position.expected_tasks.iter().any(|old| old.task_id == task.task_id) { position.expected_tasks.push(task); }
            }
        }
        let authority = self.reserve_admission(&subject.context("publication settlement subject missing")?, position,
            &serde_json::json!({"kind":"publication.settle", "original_rows":proposed, "outcomes":outcomes}))?;
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                authority.check(&tx, self.capabilities.incarnation, None)?;
                self.check_dispatch_owner(&tx)?;
                let rows = proposed.iter().map(|(id, data, revision)| -> Result<(String, String)> {
                    let current: (String, u64) = tx.query_row("SELECT o.data,i.revision FROM subject_intents i
                        JOIN operations o ON o.operation_id=i.intent_id WHERE i.intent_id=?1", [id],
                        |row| Ok((row.get(0)?, row.get(1)?)))?;
                    ensure!(current.0 == *data && current.1 == *revision,
                        "publication outcome changed after its settlement was chosen");
                    Ok((id.clone(), data.clone()))
                }).collect::<Result<Vec<_>>>()?;
                if rows.is_empty() {
                    return Ok(Vec::new());
                }
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                let mut projected = Vec::with_capacity(rows.len());
                for (id, data) in rows {
                    let operation: OperationRecord = serde_json::from_str(&data)?;
                    let resolved = operation.state == OperationState::Resolved;
                    if resolved
                        && !outcomes
                            .get(&operation.operation_id)
                            .is_some_and(|(revision, _)| *revision == operation.record_revision)
                    {
                        continue;
                    }
                    let result = serde_json::to_string(&operation)?;
                    tx.execute(
                        "UPDATE subject_intents SET state=?2,owner=?3,revision=revision+1,updated_seq=?4,result_ref=?5 WHERE intent_id=?1",
                        params![
                           id,
                            if resolved { "settled" } else { "unknown" },
                            self.capabilities.incarnation.to_string(),
                            seq.0 as i64,
                            result
                        ],
                    )?;
                    projected.push(operation.operation_id);
                    if resolved {
                        let task: Option<String> = tx
                            .query_row(
                                "SELECT data FROM tasks WHERE task_id=?1",
                                [&id],
                                |row| row.get(0),
                            )
                            .optional()?;
                        if let Some(data) = task {
                            let mut task: shenko_types::task::TaskRecord =
                                serde_json::from_str(&data)?;
                            if !task.is_terminal() && task.abort_request.is_none() {
                                task.state = shenko_types::task::TaskState::Terminal {
                                    outcome_ref: outcomes
                                        .get(&operation.operation_id)
                                        .context("resolved publication lacks its sealed outcome")?
                                        .1.clone(),
                               };
                                task.record_revision = task.record_revision.next();
                                task.updated_commit = commit;
                                task.terminal_at = Some(chrono::Utc::now());
                                tx.execute(
                                    "UPDATE tasks SET record_revision=?2,data=?3,updated_commit_seq=?4 WHERE task_id=?1",
                                    params![
                                       id,
                                        task.record_revision.0 as i64,
                                        serde_json::to_string(&task)?,
                                        seq.0 as i64
                                    ],
                                )?;
                            }
                        }
                        let receipt: Option<(String, String)> = tx.query_row(
                            "SELECT receipt_id,data FROM evidence_receipts WHERE operation_id=?1
                            ORDER BY updated_commit_seq DESC LIMIT 1", [&id],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        ).optional()?;
                        if let Some((receipt_id, receipt)) = receipt {
                            self.append_intent_result_fact(
                                &tx,
                                operation.operation_id,
                                receipt_id.parse()?,
                                &self.publication_receipt_fact(&operation, &serde_json::from_str(&receipt)?)?,
                            )?;
                        }
                    }
                }
                authority.record_admission(&tx, commit)?;
                self.intent_log(&tx, commit)?;
                tx.commit()?;
                authority.materialized();
                Ok(projected)
            },
            |error: &anyhow::Error| {
                error.is::<rusqlite::Error>()
                    || error
                        .downcast_ref::<shenko_types::error::ShenkoError>()
                        .is_some_and(|error| matches!(error, shenko_types::error::ShenkoError::Storage(_)))
            },
        )
    }
}

/// 按分支可见的已提交决定恢复每个会话的参与状态及其生效提交序号。
pub(crate) fn listening_conversations_with_seq(
    conn: &rusqlite::Connection,
    agent: EntityId,
    branch: EntityId,
) -> Result<Vec<(shenko_types::subject::PolicyIntent, i64)>> {
    use shenko_types::{output::ParticipationState, subject::{PolicyIntent, PolicyKind}};
    let mut latest = std::collections::BTreeMap::new();
    let mut query = conn.prepare_cached("SELECT i.payload, i.created_seq FROM subject_intents i JOIN subject_steps s ON s.step_id=i.step_id
        WHERE i.agent_id=?1 AND i.contract='subject.participation/v1' AND i.state='settled' AND s.branch_id=?2 AND s.step_no<=?3
        ORDER BY i.created_seq,i.intent_id")?;
    for segment in crate::subject_branches::branch_lineage(conn, branch)? {
        let max = segment.max_step_no.map(i64::try_from).transpose()?.unwrap_or(i64::MAX);
        let rows = query.query_map(
            params![agent.to_string(), segment.branch_id.to_string(), max],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )?;
        for row in rows {
            let (payload, created_seq) = row?;
            let policy: PolicyIntent = serde_json::from_str(&payload)?;
            let PolicyKind::Participation { spec, target } = &policy.kind else { anyhow::bail!("invalid participation intent"); };
            let key = (target.channel.clone(), target.account.clone(), target.tenant.clone(), target.kind.clone(), target.id.clone());
            match spec.state {
                ParticipationState::Listen => { latest.insert(key, (policy, created_seq)); }
                ParticipationState::Speak => { latest.remove(&key); }
            }
        }
    }
    Ok(latest.into_values().collect())
}

/// 按分支可见的已提交决定恢复每个会话的参与状态。
fn listening_conversations(conn: &rusqlite::Connection, agent: EntityId, branch: EntityId) -> Result<Vec<shenko_types::subject::PolicyIntent>> {
    Ok(listening_conversations_with_seq(conn, agent, branch)?.into_iter().map(|(policy, _)| policy).collect())
}

/// 该会话当前处于只接收状态时，返回生效该约定的来源事件 ID 与提交序号。
pub(crate) fn active_listen_seq(
    conn: &rusqlite::Connection,
    agent: EntityId,
    branch: EntityId,
    target: &shenko_types::output::PublicationTarget,
) -> Result<Option<(EntityId, i64)>> {
    use shenko_types::subject::PolicyKind;
    for (policy, created_seq) in listening_conversations_with_seq(conn, agent, branch)? {
        if let PolicyKind::Participation { spec, target: active } = policy.kind
            && active.channel == target.channel
            && active.account == target.account
            && active.tenant == target.tenant
            && active.kind == target.kind
            && active.id == target.id
        {
            return Ok(Some((spec.event_id, created_seq)));
        }
    }
    Ok(None)
}

/// Child completion is not cancellation. Preserve its original task revision
/// as the publication authority; cancellation consumes that same Node read
/// position and the final T1 transaction checks the actual retained parent.
fn publication_parent_authority(
    conn: &rusqlite::Connection, task: &TaskRecord,
) -> Result<Option<(TaskRecord, TaskRevision)>> {
    let Some(parent) = task.memos.get("publication_parent_task_id") else { return Ok(None); };
    let parent_id: EntityId = serde_json::from_value(parent.clone())?;
    let revision: TaskRevision = serde_json::from_value(task.memos.get("publication_parent_task_revision")
        .cloned().context("child publication authorization revision missing")?)?;
    let parent = crate::child::read_task(conn, parent_id)?.context("child publication authorizer missing")?;
    Ok(Some((parent, revision)))
}

/// The rows of a table that still hold a legacy publication target.
/// Publication intents whose target has no `schema_version` yet. Current
/// targets always serialize it, so they are filtered here instead of being
/// re-read and parsed on every open. A payload that is not valid JSON still
/// reaches the Rust parser and fails there, as before.
fn legacy_publication_rows(conn: &rusqlite::Connection) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT intent_id FROM subject_intents WHERE kind='publication' AND payload LIKE '%\"target\":%'
           AND CASE WHEN json_valid(payload)
                    THEN json_type(payload,'$.target') IS NOT NULL
                         AND json_type(payload,'$.target.schema_version') IS NULL
                    ELSE 1 END",
    )?;
    Ok(statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Rewrite one legacy publication intent payload into the versioned shape.
fn migrate_intent_payload(payload: &str) -> Result<Option<String>> {
    let mut value: serde_json::Value = serde_json::from_str(payload)?;
    let Some(target) = value.get("target") else {
        return Ok(None);
    };
    if target.get("schema_version").is_some() {
        return Ok(None);
    }
    let Some(migrated) = shenko_types::output::PublicationTarget::read_legacy(target) else {
        return Ok(None);
    };
    value["target"] = serde_json::to_value(migrated)?;
    Ok(Some(value.to_string()))
}

/// Migrate the sealed publication targets of this installation.
///
/// Older records carried a numeric id and no account scope, and the decision
/// object that contains them used the previous schema versions. They are
/// converted explicitly:
///
/// * the id becomes its exact decimal text;
/// * the account scope stays empty, because an old record carried none — an
///   unscoped target is served only by a plugin bound to a single account,
///   and the account it actually used is recorded in the operation bindings;
/// * the decision object is sealed again with the current schema versions and
///   the step points at the new object.
///
/// The previous objects stay in the CAS. Nothing is deleted and no reader
/// keeps an unversioned alias.
pub fn migrate_publication_targets(store: &Store) -> Result<usize> {
    let publication = crate::StorePublication::acquire(store.cas.base().to_owned())?;
    let permit = store.acquire_installation_maintenance_permit()?;
    migrate_publication_targets_under(store, &publication, permit.as_ref())
}

pub(crate) fn migrate_publication_targets_under(store: &Store,
    publication: &crate::StorePublication, permit: Option<&shenko_types::installation::InstallationPermit>) -> Result<usize> {
    let custody = publication.retain_cas(&store.cas)?;
    let mut migrated = 0usize;
    let legacy_intents = {
        let conn = store.ledger.conn.lock();
        legacy_publication_rows(&conn)?
    };
    for intent_id in legacy_intents {
        let payload: String = {
            let conn = store.ledger.conn.lock();
            conn.query_row(
                "SELECT payload FROM subject_intents WHERE intent_id=?1",
                [&intent_id],
                |row| row.get(0),
            )?
        };
        let Some(migrated_payload) = migrate_intent_payload(&payload)? else {
            continue;
        };
        let id = EntityId::new();
        store.ledger.with_maintenance_mutation_owned_under(custody.as_ref(), permit,
            || {
                let mut conn = store.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let seq = store.ledger.allocate_seq(&tx)?;
                tx.execute(
                    "UPDATE subject_intents SET payload=?2,revision=revision+1,updated_seq=?3 WHERE intent_id=?1",
                    params![intent_id, migrated_payload, seq.0 as i64],
                )?;
                tx.execute(
                    "INSERT OR REPLACE INTO channel_record_migrations(record_kind,record_id,from_version,to_version,source_digest,target_digest,migrated_seq)
                     VALUES('subject_intent',?1,1,?2,'','',?3)",
                    params![intent_id, PUBLICATION_TARGET_VERSION, seq.0 as i64],
                )?;
                tx.commit()?;
                Ok(())
            },
            |error: &anyhow::Error| error.is::<rusqlite::Error>(),
        )?;
        migrated += 1;
        let _ = id;
    }
    migrated += migrate_decision_objects(store, custody.as_ref(), permit)?;
    Ok(migrated)
}

/// Rewrite the committed decision objects that still hold a legacy target.
fn migrate_decision_objects(store: &Store,
    custody: &crate::roots::CasWriteLease, permit: Option<&shenko_types::installation::InstallationPermit>) -> Result<usize> {
    let steps: Vec<(String, String)> = {
        let conn = store.ledger.conn.lock();
        // Runs on every Store open. A decision sealed at a schema newer than
        // the legacy one already carries versioned targets, so only legacy
        // (or unlabelled) decisions are loaded and read from CAS.
        let mut statement = conn.prepare(
            "SELECT step_id,data FROM subject_steps WHERE state='committed'
              AND COALESCE(json_extract(data,'$.decision_ref.codec.major'),0)<=?1 ORDER BY step_no",
        )?;
        statement
            .query_map([LEGACY_DECISION_SCHEMA_VERSION], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut migrated = 0usize;
    for (step_id, data) in steps {
        let step: shenko_types::subject::SubjectStep = serde_json::from_str(&data)?;
        let Some(decision_ref) = step.decision_ref.clone() else {
            continue;
        };
        if decision_ref.codec.major > LEGACY_DECISION_SCHEMA_VERSION {
            continue;
        }
        let bytes = match store.cas.read_object(&decision_ref.digest) {
            Ok(bytes) => bytes,
            Err(_) => continue,
        };
        let Ok(mut decision) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        if !decision_has_legacy_target(&decision) {
            continue;
        }
        rewrite_legacy_targets(&mut decision);
        let new_bytes = serde_json::to_vec(&decision)?;
        let sealed = store.cas.seal_object(
            &new_bytes,
            "application/json",
            "decisions",
            "StepDecision",
            PUBLICATION_TARGET_DECISION_VERSION,
        )?;
        store.ledger.with_maintenance_mutation_owned_under(custody, permit,
            || {
                let mut conn = store.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let seq = store.ledger.allocate_seq(&tx)?;
                let mut step: shenko_types::subject::SubjectStep = serde_json::from_str(&data)?;
                step.decision_ref = Some(sealed.object.clone());
                tx.execute(
                    "UPDATE subject_steps SET data=?2 WHERE step_id=?1",
                    params![step_id, serde_json::to_string(&step)?],
                )?;
                // A frozen child input points at the same decision object. It
                // must follow, or the child could no longer read its own
                // decision.
                tx.execute(
                    "UPDATE tasks SET data=json_set(data,'$.input_ref',json(?2))
                     WHERE json_extract(data,'$.input_ref.digest')=?1
                       AND json_extract(data,'$.state.status') IS NOT 'terminal'",
                    params![decision_ref.digest.to_string(), serde_json::to_string(&sealed.object)?],
                )?;
                // The migration record names what actually happened: the
                // decision went from the legacy schema to the one this
                // rewrite produces, and the digests point at the old and the
                // new object. A record whose columns do not match their
                // values is worse than no record: the obligation creation
                // binding reads it back.
                tx.execute(
                    "INSERT OR REPLACE INTO channel_record_migrations(record_kind,record_id,from_version,to_version,source_digest,target_digest,migrated_seq)
                     VALUES('subject_step',?1,?2,?3,?4,?5,?6)",
                    params![
                        step_id,
                        LEGACY_DECISION_SCHEMA_VERSION,
                        PUBLICATION_TARGET_DECISION_VERSION,
                        decision_ref.digest.to_string(),
                        sealed.object.digest.to_string(),
                        seq.0 as i64,
                    ],
                )?;
                tx.commit()?;
                Ok(())
            },
            |error: &anyhow::Error| error.is::<rusqlite::Error>(),
        )?;
        migrated += 1;
    }
    Ok(migrated)
}

/// Whether a decision object still holds a target without a version.
pub(crate) fn decision_has_legacy_target(decision: &serde_json::Value) -> bool {
    if let Some(intents) = decision.get("publication_intents").and_then(|v| v.as_array()) {
        for intent in intents {
            if let Some(target) = intent.get("target") {
                if target.get("schema_version").is_none() {
                    return true;
                }
            }
        }
    }
    if let Some(controls) = decision
        .get("output")
        .and_then(|output| output.get("controls"))
        .and_then(|v| v.as_array())
    {
        for control in controls {
            if let Some(target) = control.pointer("/action/target") {
                if target.get("schema_version").is_none() {
                    return true;
                }
            }
        }
    }
    false
}

/// Rewrite every legacy target of a decision object and bump its versions.
pub(crate) fn rewrite_legacy_targets(decision: &mut serde_json::Value) {
    if let Some(intents) = decision
        .get_mut("publication_intents")
        .and_then(|v| v.as_array_mut())
    {
        for intent in intents.iter_mut() {
            if let Some(target) = intent.get_mut("target") {
                if target.get("schema_version").is_none() {
                    if let Some(migrated) =
                        shenko_types::output::PublicationTarget::read_legacy(target)
                    {
                        *target = serde_json::to_value(migrated).unwrap_or(serde_json::Value::Null);
                    }
                }
            }
        }
    }
    if let Some(controls) = decision
        .get_mut("output")
        .and_then(|output| output.get_mut("controls"))
        .and_then(|v| v.as_array_mut())
    {
        for control in controls.iter_mut() {
            if let Some(target) = control.pointer_mut("/action/target") {
                if target.get("schema_version").is_none() {
                    if let Some(migrated) =
                        shenko_types::output::PublicationTarget::read_legacy(target)
                    {
                        *target = serde_json::to_value(migrated).unwrap_or(serde_json::Value::Null);
                    }
                }
            }
        }
    }
    if let Some(object) = decision.as_object_mut() {
        if object.get("schema_version").and_then(|v| v.as_u64()) == Some(7) {
            object.insert("schema_version".to_string(), serde_json::json!(8));
        }
    }
    if let Some(output) = decision
        .get_mut("output")
        .and_then(|output| output.as_object_mut())
    {
        if output.get("schema_version").and_then(|v| v.as_u64()) == Some(4) {
            output.insert("schema_version".to_string(), serde_json::json!(5));
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn open_scan_selects_only_unversioned_publication_targets() -> anyhow::Result<()> {
        let conn = rusqlite::Connection::open_in_memory()?;
        conn.execute_batch(
            r#"CREATE TABLE subject_intents(intent_id TEXT, kind TEXT, payload TEXT);
               INSERT INTO subject_intents VALUES
                 ('legacy','publication','{"target":{"kind":"qq_group","id":7}}'),
                 ('current','publication','{"target":{"schema_version":3,"kind":"qq_group","id":"7"}}'),
                 ('broken','publication','{"target":'),
                 ('other','reply','{"target":{"kind":"qq_group","id":7}}');"#,
        )?;
        let mut rows = super::legacy_publication_rows(&conn)?;
        rows.sort();
        assert_eq!(rows, ["broken", "legacy"]);
        Ok(())
    }
}
