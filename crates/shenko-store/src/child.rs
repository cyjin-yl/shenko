//! Durable finite native-child dispatch on the existing task/operation ledger.
//! No second task platform: S1 owns intent, this module owns CAS transitions,
//! and native handlers own real execution plus E1 evidence.
use crate::{Store, intents::insert_task};
use anyhow::{Context as _, Result, ensure};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shenko_types::{
    commit::CommitRef,
    evidence::EvidenceReceipt,
    ids::*,
    inbox::{CHILD_DIALOGUE_SOURCE, InboxEvent, InboxEventKind},
    object::{Digest, ObjectRef},
    operation::*,
    subject::{SubjectBranchHead, SubjectMode, SubjectStep},
    task::*,
};
use shenko_types::error::ShenkoError;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Low-water mark of a ready-native-result scan on one head branch. Opaque:
/// it is derived again from dispositions whenever the head branch changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeResultCursor {
    branch_id: String,
    floor: i64,
}

/// Ready rows (identity and original bytes) and the cursor for the next page.
pub type NativeResultPage = (Vec<(EntityId, String)>, Option<NativeResultCursor>);

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS task_results(
 result_id TEXT PRIMARY KEY, task_id TEXT NOT NULL UNIQUE, agent_id TEXT NOT NULL,
 kind TEXT NOT NULL, data TEXT NOT NULL, commit_seq INTEGER NOT NULL,
 created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS task_results_agent ON task_results(agent_id,commit_seq,result_id);
CREATE INDEX IF NOT EXISTS inbox_task_result_ready ON inbox_events(agent_id,kind,consumed,event_id);
-- Native results in arrival (rowid) order: the ready page seeks from its
-- low-water mark instead of re-deciding the whole history every 250 ms. Its
-- WHERE must stay textually implied by the page's kind/source terms.
CREATE INDEX IF NOT EXISTS inbox_native_results ON inbox_events(agent_id)
 WHERE kind='task_result' AND source='native-child';
-- The native dispatcher scans live tasks four times a second while `tasks`
-- keeps every historical row; this index holds only the live ones, in scan
-- order. Its WHERE must stay textually identical to the scans' status term.
CREATE INDEX IF NOT EXISTS tasks_dispatchable ON tasks(created_at,task_id)
 WHERE json_extract(data,'$.state.status') IN ('pending','running','completing');
-- Child lookups by owning task (a Completing parent asks every pass).
CREATE INDEX IF NOT EXISTS tasks_owner_task ON tasks(json_extract(data,'$.owner.id'))
 WHERE json_extract(data,'$.owner.kind')='task';
CREATE TABLE IF NOT EXISTS child_subject_dialogue(
 message_id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, event_id TEXT NOT NULL,
 payload TEXT NOT NULL, decision_ref TEXT NOT NULL, state TEXT NOT NULL,
 created_seq INTEGER NOT NULL, updated_seq INTEGER NOT NULL, result_ref TEXT);
CREATE INDEX IF NOT EXISTS child_subject_dialogue_agent
 ON child_subject_dialogue(agent_id,state,updated_seq,message_id);
"#;

pub const NATIVE_INPUT: &str = "native_input";
pub const NATIVE_CHILD: &str = "native_child";
pub const NATIVE_OPERATION_ID: &str = "native_operation_id";
pub const NATIVE_RESULT_ID: &str = "native_result_id";
pub const NATIVE_RECOVERY: &str = "native_recovery";
pub const NATIVE_PARK: &str = "native_park";
/// Longest wait between two queries of one unresolved original operation.
const MAX_RECONCILE_DELAY_SECS: i64 = 60;
const RECONCILING: &str = "reconciling";
pub const NATIVE_COMPLETION: &str = "native_completion";
pub const NATIVE_ASSIGNMENT: &str = "native_execution_assignment";
pub const NATIVE_IMPLEMENTATION_ARTIFACT: &str = "native_implementation_artifact";
pub const NATIVE_SETTLEMENT_ONLY: &str = "native_settlement_only";
pub const NATIVE_DISPATCH: &str = "native_dispatch_committed";
/// A running native generation was asked to yield at its next safe boundary.
/// This is not an abort: the original provider request still owns its E1.
pub const NATIVE_GENERATION_YIELD: &str = "native_generation_yield";
pub const COGNITION_IMPORTED: &str = "cognition_imported";
/// The contract of a real child dialogue delivery: the owner's message is
/// bound to one live endpoint task and delivered into that endpoint's inbox.
/// A dialogue intent with this contract is never left blocked for a missing
/// dispatcher.
pub const CHILD_DIALOGUE_CONTRACT: &str = "shenko.child/dialogue/1";
/// The task memo that holds the messages delivered to this endpoint.
pub const DIALOGUE_INBOX: &str = "child_dialogue_inbox";
/// The largest dialogue body a finite child can read without truncation.
pub const MAX_CHILD_DIALOGUE_BYTES: usize = 64 * 1024;

/// One delivered message, bound to the endpoint it was delivered to.
///
/// The binding is the endpoint's own identity at delivery time: its task id,
/// its record revision, the invocation it was running under and the
/// authority it ran with. A message delivered to an endpoint that has since
/// finished or been cancelled is a late fact, never a delivery to a newer
/// authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialogueDelivery {
    pub intent_id: EntityId,
    pub target_task_id: EntityId,
    pub message: String,
    pub in_reply_to: Option<EntityId>,
    /// The subject step that authored the message: the causal revision.
    pub sender_step_id: EntityId,
    /// The endpoint's record revision the message was bound to.
    pub target_revision: u64,
    /// The endpoint's invocation at delivery time, when it was running.
    pub target_invocation_id: Option<EntityId>,
    /// The authority the endpoint ran under.
    pub authority_delegation_id: Option<EntityId>,
    pub delivered_at: chrono::DateTime<chrono::Utc>,
    /// The peer child that wrote the message. `None` is the subject: the
    /// message came from a subject step (`sender_step_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_task_id: Option<EntityId>,
    /// The name the sender goes by in its team, when it is a peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_name: Option<String>,
}

/// The task memo where a child records what became of each message it sent
/// to a peer. It is written in the same transaction as the delivery, so a
/// retried send after a crash finds its own earlier outcome and never
/// delivers the same message twice.
pub const PEER_OUTBOX: &str = "child_peer_outbox";

/// The task memo that records child-to-subject dialogue outcomes.
pub const SUBJECT_OUTBOX: &str = "child_subject_outbox";

/// What became of one message a child sent to a peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSend {
    pub message_id: EntityId,
    /// The sender step that wrote the message.
    pub step_index: u32,
    /// The peer name the sender used.
    pub to: String,
    /// The recipient task, when the name resolved to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_task_id: Option<EntityId>,
    /// `delivered`, or `undelivered` with a reason code: `unknown_name`,
    /// `ambiguous_name` (from the runtime's resolution), `missing`,
    /// `foreign`, `cancelled`, `finished` or `message_too_large`. Codes, not
    /// prose: the reader renders them in its own words.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One message a child addresses to a peer, as the runtime hands it to the
/// store. The recipient is already resolved by the child runtime, which
/// owns what a team is; the store owns only the atomic, idempotent write.
#[derive(Debug, Clone)]
pub struct PeerMessage {
    pub message_id: EntityId,
    pub sender_task_id: EntityId,
    pub sender_name: String,
    /// The sender's step operation that wrote the message.
    pub sender_operation_id: EntityId,
    pub step_index: u32,
    pub to: String,
    pub recipient_task_id: Option<EntityId>,
    /// Why the name resolved to no recipient, as a reason code.
    pub unresolved_reason: Option<String>,
    pub message: String,
}

/// One message a finite child addresses to its subject. The runtime resolves
/// no recipient: the sender's own task binding is the only possible subject.
#[derive(Debug, Clone)]
pub struct ChildSubjectMessage {
    pub message_id: EntityId,
    pub sender_task_id: EntityId,
    /// The child's sealed step operation that authored the message.
    pub sender_step_id: EntityId,
    pub sender_role_revision: String,
    pub step_index: u32,
    pub in_reply_to: Option<EntityId>,
    /// A prior question this message explicitly replaces. The prior fact is
    /// retained and marked superseded only if the subject has not processed it.
    pub supersedes: Option<EntityId>,
    pub message: String,
    pub attachments: Vec<ObjectRef>,
}

/// The durable envelope presented to the subject for one child message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubjectDialogueMessage {
    pub schema_version: u32,
    pub message_id: EntityId,
    pub event_id: EntityId,
    pub agent_id: EntityId,
    pub sender_task_id: EntityId,
    pub sender_step_id: EntityId,
    pub sender_role_revision: String,
    pub sender_task_revision: u64,
    pub conversation_id: EntityId,
    pub in_reply_to: Option<EntityId>,
    pub supersedes: Option<EntityId>,
    pub source: String,
    pub attachments: Vec<ObjectRef>,
    pub message: String,
    /// `received`, `delivered`, `processed` or `superseded`.
    pub state: String,
    pub state_history: Vec<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// What became of one child-to-subject message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubjectSend {
    pub message_id: EntityId,
    /// `delivered`, or `undelivered` with a stable reason code.
    pub state: String,
    pub reason: Option<String>,
}

/// Atomic send-boundary transition recorded in the task ledger itself.
/// Serialization with `request_native_cancellation` and authority changes is
/// the immediate write transaction, so exactly one side wins the race.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeDispatchTransition {
    /// The caller now durably owns the single armed send for this attempt.
    Won,
    /// This attempt has a dispatch commit, or a legacy task-wide commit cannot
    /// be attributed to an attempt. The caller must not
    /// send again and must keep the original attempt recoverable.
    AlreadyCommitted,
    /// The invocation lost authority (cancellation, stale revision/generation,
    /// inactive owner) before any dispatch committed.
    Fenced,
}

#[derive(Debug, Clone)]
pub struct NativeTaskClaim {
    pub task: TaskRecord,
    pub invocation: TaskInvocation,
    pub operation_id: EntityId,
    pub result_id: EntityId,
    pub software_generation: RuntimeGeneration,
    pub settlement_only: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TaskCancellation {
    pub cancelled: Vec<EntityId>,
    pub already_terminal: Vec<EntityId>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DispatchCommit {
    operation_id: EntityId,
    invocation_id: EntityId,
    task_revision: TaskRevision,
    commit: CommitRef,
}

/// Add a new attempt's marker to a task already checked by its caller's
/// immediate transaction. The caller owns authority checks and persistence;
/// this shared encoder never replaces a previous send or a legacy marker.
pub(crate) fn insert_native_dispatch_marker(
    task: &mut TaskRecord,
    ctx: &TaskInvocation,
    operation_id: EntityId,
    attempt_id: EntityId,
    commit: CommitRef,
) -> Result<()> {
    ensure!(task.task_id == ctx.task_id, "native dispatch task identity mismatch");
    let attempt_key = attempt_id.to_string();
    let value = serde_json::to_value(DispatchCommit {
        operation_id,
        invocation_id: ctx.invocation_id,
        task_revision: ctx.task_revision,
        commit,
    })?;
    let marker = task.memos.entry(NATIVE_DISPATCH).or_insert_with(||
        serde_json::json!({"schema_version": 2, "attempts": {}}));
    ensure!(marker.get("schema_version").and_then(|v| v.as_u64()) == Some(2),
        "unsupported native dispatch marker");
    let attempts = marker.get_mut("attempts").and_then(|v| v.as_object_mut())
        .context("invalid native dispatch attempt ledger")?;
    ensure!(!attempts.contains_key(&attempt_key), "native dispatch attempt already committed");
    attempts.insert(attempt_key, value);
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CompletionMemo {
    pub operation_id: EntityId,
    pub receipt_id: EntityId,
    pub invocation_id: EntityId,
    pub outcome: TaskOutcome,
    pub result: Option<serde_json::Value>,
    pub evidence_ref: ObjectRef,
}

/// The complete startup scan, including rows that remain on another branch.
/// Rechecking this snapshot prevents a concurrent insertion or owner change
/// from turning a prepared batch into a different recovery decision.
#[derive(Serialize)]
struct NativeRecoverySnapshot {
    candidates: Vec<(String, TaskRecord)>,
    heads: BTreeMap<EntityId, SubjectBranchHead>,
    authority_tasks: BTreeMap<EntityId, TaskRecord>,
    selected: Vec<EntityId>,
    inactive_owners: BTreeSet<EntityId>,
}

struct NativeRecoveryPlan {
    snapshot: NativeRecoverySnapshot,
    positions: Vec<(SubjectBranchHead, crate::authority::AdmissionPosition)>,
}

pub fn memo_uuid(task: &TaskRecord, key: &str) -> Option<EntityId> {
    task.memos
        .get(key)
        .and_then(serde_json::Value::as_str)
        .and_then(|value| value.parse().ok())
}

pub fn memo_flag(task: &TaskRecord, key: &str) -> bool {
    task.memos
        .get(key)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

pub fn park_reason(task: &TaskRecord) -> Option<&str> {
    task.memos.get(NATIVE_PARK).and_then(|value| value.as_str())
}

impl Store {
    /// Native installation seals the actual executable before registration.
    /// Freeze its typed CAS root with the claim; legacy/external providers
    /// without a local object retain their existing explicit identity only.
    pub(crate) fn retained_native_implementation(
        &self, implementation: &ImplementationRef,
    ) -> Result<Option<ObjectRef>> {
        let Some(bytes) = self.cas.object_size(&implementation.artifact_digest) else { return Ok(None); };
        Ok(Some(ObjectRef {
            digest: implementation.artifact_digest.clone(), bytes,
            media_type: "application/octet-stream".into(),
            store_namespace: "native-implementation".into(),
            locator: format!("native:executable/{}", implementation.artifact_digest),
            codec: shenko_types::object::SchemaRef { name: "native-executable".into(), major: 1,
                digest: Digest::blake3(b"native-executable") },
        }))
    }

    /// The messages delivered to this endpoint that it has not taken yet.
    /// They are durable facts on the task row, not an in-memory queue.
    pub fn pending_child_dialogue(&self, task_id: EntityId) -> Result<Vec<DialogueDelivery>> {
        let task = self.external_task(task_id)?;
        let Some(value) = task.memos.get(DIALOGUE_INBOX) else {
            return Ok(vec![]);
        };
        Ok(serde_json::from_value(value.clone())?)
    }

    /// The frozen input a native task runs with, read from where its
    /// admission put it: inside the subject decision that delegated it, or as
    /// the task's own sealed object. The store wrote that encoding, so the
    /// store reads it; the runtime, the trajectory view and a child reading
    /// its team peers all use this one reader.
    pub fn native_task_input(&self, task: &TaskRecord) -> Result<serde_json::Value> {
        let bytes = self.cas.read_object(&task.input_ref.digest)?;
        ensure!(
            bytes.len() as u64 == task.input_ref.bytes
                && Digest::blake3(&bytes) == task.input_ref.digest,
            "native_input_object_mismatch"
        );
        match task
            .memos
            .get(NATIVE_INPUT)
            .and_then(|value| value.as_str())
        {
            Some("subject_decision") => {
                let decision: shenko_types::subject::StepDecision = serde_json::from_slice(&bytes)?;
                // Existing finite children can still hold an immutable schema-4
                // S1 decision. Waits use schema 6, model children schema 7,
                // versioned publication targets schema 8 and reconciliation
                // acknowledgements schema 9; all bind the same native
                // delegation field without rewriting the historical CAS object.
                ensure!(
                    matches!(decision.schema_version, 4 | 6 | 7 | 8 | 9),
                    "unsupported_decision_schema"
                );
                let intent = decision
                    .delegated_task_intents
                    .iter()
                    .find(|intent| intent.intent_id == task.task_id)
                    .context("native_delegation_missing_from_frozen_decision")?;
                let definition = intent
                    .definition
                    .as_ref()
                    .context("missing_explicit_native_definition")?;
                ensure!(
                    definition.kind == task.kind
                        && definition.definition_version == task.definition_version,
                    "native_definition_identity_mismatch"
                );
                Ok(definition.input.clone())
            }
            Some("object") => Ok(serde_json::from_slice(&bytes)?),
            _ => anyhow::bail!("unknown_native_input_encoding"),
        }
    }

    /// What became of the messages this child sent to its peers.
    pub fn peer_outbox(&self, task_id: EntityId) -> Result<Vec<PeerSend>> {
        let task = self.external_task(task_id)?;
        Ok(task
            .memos
            .get(PEER_OUTBOX)
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()?
            .unwrap_or_default())
    }

    /// What became of the messages this child sent to its subject.
    pub fn subject_outbox(&self, task_id: EntityId) -> Result<Vec<SubjectSend>> {
        let task = self.external_task(task_id)?;
        Ok(task
            .memos
            .get(SUBJECT_OUTBOX)
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()?
            .unwrap_or_default())
    }

    /// Deliver one finite child's message to its subject inbox and record the
    /// outcome on the sender in the same transaction. The deterministic
    /// message id is the idempotency key; the subject's later non-deferred
    /// disposition is the only transition to `processed`.
    pub fn deliver_child_subject_dialogue(
        &self,
        ctx: &TaskInvocation,
        message: &ChildSubjectMessage,
    ) -> Result<SubjectSend> {
        if let Some(done) = self.subject_outbox(message.sender_task_id)?
            .into_iter()
            .find(|sent| sent.message_id == message.message_id)
        {
            return Ok(done);
        }
        ensure!(ctx.task_id == message.sender_task_id, "subject dialogue invocation task mismatch");
        ensure!(!message.message.trim().is_empty(), "empty subject dialogue message");
        ensure!(message.message.len() <= MAX_CHILD_DIALOGUE_BYTES, "subject dialogue message too large");
        let sender = self.external_task(message.sender_task_id)?;
        let dialogue = SubjectDialogueMessage {
            schema_version: 1,
            message_id: message.message_id,
            event_id: message.message_id,
            agent_id: sender.agent_id,
            sender_task_id: message.sender_task_id,
            sender_step_id: message.sender_step_id,
            sender_role_revision: message.sender_role_revision.clone(),
            sender_task_revision: sender.record_revision.0,
            conversation_id: message.sender_task_id,
            in_reply_to: message.in_reply_to,
            supersedes: message.supersedes,
            source: CHILD_DIALOGUE_SOURCE.to_string(),
            attachments: message.attachments.clone(),
            message: message.message.clone(),
            state: "delivered".into(),
            state_history: vec!["received".into(), "delivered".into()],
            created_at: chrono::Utc::now(),
        };
        let event = InboxEvent {
            event_id: message.message_id,
            kind: InboxEventKind::SystemEvent,
            payload: serde_json::to_value(&dialogue)?,
            created_at: dialogue.created_at,
            source: CHILD_DIALOGUE_SOURCE.to_string(),
        };
        let event_json = serde_json::to_value(&event)?;
        crate::external::validate_original_event(
            event.event_id,
            "system_event",
            CHILD_DIALOGUE_SOURCE,
            &event_json,
        )?;
        let serialized_event = serde_json::to_string(&event_json)?;
        let dialogue_ref = self.cas.seal_object(
            &serde_json::to_vec(&dialogue)?,
            "application/json",
            "dialogues",
            "ChildSubjectDialogue",
            1,
        )?.object;
        let authority = self.reserve_task_control(
            message.sender_task_id,
            "subject-dialogue",
            &serde_json::json!({
                "kind": "native.subject_dialogue",
                "invocation": ctx,
                "message": dialogue,
                "dialogue_ref": dialogue_ref,
            }),
        )?;
        authority.with_mutation(
            &self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let Some(mut sender) = read_task(&tx, message.sender_task_id)? else {
                    anyhow::bail!("subject dialogue sender does not exist");
                };
                let mut outbox: Vec<SubjectSend> = sender
                    .memos
                    .get(SUBJECT_OUTBOX)
                    .map(|value| serde_json::from_value(value.clone()))
                    .transpose()?
                    .unwrap_or_default();
                if let Some(done) = outbox.iter().find(|sent| sent.message_id == message.message_id) {
                    return Ok(done.clone());
                }
                authority.check(&tx, self.capabilities.incarnation, Some(sender.agent_id))?;
                ensure!(self.native_invocation_current_tx(&tx, &sender, ctx)?,
                    "stale subject dialogue invocation");
                ensure!(!memo_flag(&sender, NATIVE_SETTLEMENT_ONLY),
                    "settlement invocation cannot send a subject dialogue message");
                ensure!(!message.message.trim().is_empty(), "empty subject dialogue message");
                ensure!(message.message.len() <= MAX_CHILD_DIALOGUE_BYTES,
                    "subject dialogue message too large");
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                if let Some(previous) = message.supersedes {
                    tx.execute(
                        "UPDATE child_subject_dialogue SET state='superseded',result_ref=?3,updated_seq=?4
                         WHERE message_id=?1 AND agent_id=?2 AND state='delivered'",
                        params![
                            previous.to_string(),
                            sender.agent_id.to_string(),
                            format!("superseded by child message:{}", message.message_id),
                            seq.0 as i64,
                        ],
                    )?;
                }
                let existing: Option<(String, String, String)> = tx
                    .query_row(
                        "SELECT agent_id,source,data FROM inbox_events WHERE event_id=?1",
                        params![message.message_id.to_string()],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                if let Some((stored_agent, stored_source, stored_data)) = existing {
                    ensure!(stored_agent == sender.agent_id.to_string()
                        && stored_source == CHILD_DIALOGUE_SOURCE
                        && stored_data == serialized_event,
                        "subject dialogue event identity conflicts with its durable original");
                } else {
                    tx.execute(
                        "INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data)
                         VALUES(?1,?2,'system_event',?3,0,?4)",
                        params![
                            message.message_id.to_string(),
                            sender.agent_id.to_string(),
                            CHILD_DIALOGUE_SOURCE,
                            serialized_event,
                        ],
                    )?;
                }
                let existing_dialogue: Option<(String, String)> = tx
                    .query_row(
                        "SELECT agent_id,payload FROM child_subject_dialogue WHERE message_id=?1",
                        params![message.message_id.to_string()],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let payload = serde_json::to_string(&dialogue)?;
                if let Some((stored_agent, stored_payload)) = existing_dialogue {
                    ensure!(stored_agent == sender.agent_id.to_string() && stored_payload == payload,
                        "subject dialogue intent identity conflicts with its durable original");
                } else {
                    tx.execute(
                        "INSERT INTO child_subject_dialogue
                         (message_id,agent_id,event_id,payload,decision_ref,state,created_seq,updated_seq,result_ref)
                         VALUES(?1,?2,?1,?3,?4,'delivered',?5,?5,NULL)",
                        params![
                            message.message_id.to_string(),
                            sender.agent_id.to_string(),
                            payload,
                            serde_json::to_string(&dialogue_ref)?,
                            seq.0 as i64,
                        ],
                    )?;
                }
                let outcome = SubjectSend {
                    message_id: message.message_id,
                    state: "delivered".into(),
                    reason: None,
                };
                outbox.push(outcome.clone());
                sender.memos.insert(SUBJECT_OUTBOX.into(), serde_json::to_value(&outbox)?);
                sender.record_revision = sender.record_revision.next();
                sender.updated_commit = commit;
                write_task(&tx, &sender)?;
                authority.record_admission(&tx, commit)?;
                child_log(&tx, self, commit, 1)?;
                tx.commit()?;
                authority.materialized();
                Ok(outcome)
            },
            storage_failure,
        )
    }

    /// Settle child-to-subject messages that this committed step actually
    /// disposed. Deferred input remains delivered and selectable; a summary,
    /// delegation or silence is never treated as processing the original.
    pub(crate) fn settle_child_subject_dialogue(
        &self,
        tx: &Transaction<'_>,
        head: &SubjectBranchHead,
        step: &SubjectStep,
        dispositions: &[shenko_types::subject::EventDisposition],
        seq: u64,
    ) -> Result<(), ShenkoError> {
        for disposition in dispositions {
            if disposition.disposition == shenko_types::subject::Disposition::Deferred {
                continue;
            }
            tx.execute(
                "UPDATE child_subject_dialogue SET state='processed',result_ref=?3,updated_seq=?4
                 WHERE message_id=?1 AND agent_id=?2 AND state='delivered'",
                params![
                    disposition.event_id.to_string(),
                    head.agent_id.to_string(),
                    format!("processed by subject step:{}", step.step_id),
                    seq as i64,
                ],
            ).map_err(crate::store::storage_error)?;
        }
        Ok(())
    }

    /// Deliver one message from a child to a peer, and record its outcome on
    /// the sender, in one transaction.
    ///
    /// The sender's outbox is the idempotency record: a message id that is
    /// already there returns its recorded outcome, so a retry after a crash
    /// never delivers twice even when the recipient has since read and
    /// removed it. A recipient that is missing, belongs to another subject,
    /// was cancelled or already finished is an honest `undelivered` fact; the
    /// message is never handed to a newer authority. Delivering wakes a
    /// recipient parked on its discussion. Recorded outcomes remain readable
    /// after cancellation, dispatcher replacement or writer closure; only a
    /// fresh send requires the sender's current invocation and authority.
    pub fn deliver_peer_dialogue(
        &self,
        ctx: &TaskInvocation,
        message: &PeerMessage,
    ) -> Result<PeerSend> {
        if let Some(done) = self.peer_outbox(message.sender_task_id)?
            .into_iter().find(|sent| sent.message_id == message.message_id)
        {
            return Ok(done);
        }
        ensure!(ctx.task_id == message.sender_task_id, "peer message invocation task mismatch");
        let (positions, recipient_snapshot, key) = {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction()?;
            let sender = read_task(&tx, message.sender_task_id)?
                .context("peer message sender does not exist")?;
            ensure!(self.native_invocation_current_tx(&tx, &sender, ctx)?,
                "stale peer message invocation");
            ensure!(!memo_flag(&sender, NATIVE_SETTLEMENT_ONLY),
                "settlement invocation cannot send a peer message");
            ensure!(!message.message.trim().is_empty(), "empty peer message");
            let mut positions = vec![self.task_admission_position_tx(&tx, &sender, String::new())?];
            let recipient = message.recipient_task_id
                .map(|id| read_task(&tx, id)).transpose()?.flatten();
            if let Some(recipient) = &recipient
                && message.message.len() <= MAX_CHILD_DIALOGUE_BYTES
                && recipient.agent_id == sender.agent_id
                && recipient.abort_request.is_none() && !recipient.is_terminal()
            {
                // Inbox publication consumes the recipient revision too. Its
                // owner need not be executing merely to receive a message.
                positions.push(self.task_recovery_position_tx(&tx, recipient, String::new())?);
            } else if let Some(recipient) = &recipient
                && recipient.agent_id == sender.agent_id
            {
                positions[0].1.reads.push(crate::authority::task_revision_position(recipient));
                positions[0].1.expected_tasks.push(recipient.clone());
            }
            let key = format!("task/{}/peer-send/{}/{}", sender.task_id,
                message.message_id, sender.record_revision.0);
            (positions, serde_json::to_value(&recipient)?, key)
        };
        let authority = self.reserve_task_batch_admission(positions, key, &serde_json::json!({
            "kind":"native.peer_send", "invocation":ctx,
            "message": {
                "message_id":message.message_id, "sender_task_id":message.sender_task_id,
                "sender_name":message.sender_name, "sender_operation_id":message.sender_operation_id,
                "step_index":message.step_index, "to":message.to,
                "recipient_task_id":message.recipient_task_id,
                "unresolved_reason":message.unresolved_reason, "message":message.message,
            },
            "recipient":recipient_snapshot,
        }))?;
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let Some(mut sender) = read_task(&tx, message.sender_task_id)? else {
                    anyhow::bail!(
                        "peer message sender {} does not exist",
                        message.sender_task_id
                    );
                };
                let mut outbox: Vec<PeerSend> = sender
                    .memos
                    .get(PEER_OUTBOX)
                    .map(|value| serde_json::from_value(value.clone()))
                    .transpose()?
                    .unwrap_or_default();
                if let Some(done) = outbox
                    .iter()
                    .find(|sent| sent.message_id == message.message_id)
                {
                    return Ok(done.clone());
                }
                authority.check(&tx, self.capabilities.incarnation, Some(sender.agent_id))?;
                ensure!(self.native_invocation_current_tx(&tx, &sender, ctx)?,
                    "stale peer message invocation");
                ensure!(!memo_flag(&sender, NATIVE_SETTLEMENT_ONLY),
                    "settlement invocation cannot send a peer message");
                ensure!(!message.message.trim().is_empty(), "empty peer message");
                let recipient = message.recipient_task_id
                    .map(|id| read_task(&tx, id)).transpose()?.flatten();
                ensure!(serde_json::to_value(&recipient)? == recipient_snapshot,
                    "peer message recipient changed after its authority plan was frozen");
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                let undelivered = |reason: &str| PeerSend {
                    message_id: message.message_id,
                    step_index: message.step_index,
                    to: message.to.clone(),
                    recipient_task_id: message.recipient_task_id,
                    state: "undelivered".into(),
                    reason: Some(reason.into()),
                };
                // Refuse oversized bodies before publishing a peer inbox entry.
                let outcome = match message.recipient_task_id {
                    _ if message.message.len() > MAX_CHILD_DIALOGUE_BYTES => {
                        undelivered("message_too_large")
                    }
                    None => undelivered(
                        message
                            .unresolved_reason
                            .as_deref()
                            .unwrap_or("unknown_name"),
                    ),
                    Some(_) => match recipient {
                        None => undelivered("missing"),
                        Some(recipient) if recipient.agent_id != sender.agent_id => {
                            undelivered("foreign")
                        }
                        Some(recipient) if recipient.abort_request.is_some() => {
                            undelivered("cancelled")
                        }
                        Some(recipient) if recipient.is_terminal() => undelivered("finished"),
                        Some(mut recipient) => {
                            let mut inbox: Vec<DialogueDelivery> = recipient
                                .memos
                                .get(DIALOGUE_INBOX)
                                .map(|value| serde_json::from_value(value.clone()))
                                .transpose()?
                                .unwrap_or_default();
                            inbox.push(DialogueDelivery {
                                intent_id: message.message_id,
                                target_task_id: recipient.task_id,
                                message: message.message.clone(),
                                in_reply_to: None,
                                sender_step_id: message.sender_operation_id,
                                target_revision: recipient.record_revision.0,
                                target_invocation_id: match &recipient.state {
                                    TaskState::Running { invocation_id, .. } => {
                                        Some(*invocation_id)
                                    }
                                    _ => None,
                                },
                                authority_delegation_id: Some(match &recipient.owner {
                                    TaskOwner::Task { id } => *id,
                                    TaskOwner::Conversation { id } => *id,
                                }),
                                delivered_at: chrono::Utc::now(),
                                sender_task_id: Some(message.sender_task_id),
                                sender_name: Some(message.sender_name.clone()),
                            });
                            recipient
                                .memos
                                .insert(DIALOGUE_INBOX.into(), serde_json::to_value(&inbox)?);
                            if matches!(
                                recipient.dispatch_eligibility,
                                DispatchEligibility::Parked { .. }
                            ) {
                                recipient.dispatch_eligibility = DispatchEligibility::Ready;
                            }
                            recipient.record_revision = recipient.record_revision.next();
                            recipient.updated_commit = commit;
                            write_task(&tx, &recipient)?;
                            PeerSend {
                                message_id: message.message_id,
                                step_index: message.step_index,
                                to: message.to.clone(),
                                recipient_task_id: Some(recipient.task_id),
                                state: "delivered".into(),
                                reason: None,
                            }
                        }
                    },
                };
                outbox.push(outcome.clone());
                sender
                    .memos
                    .insert(PEER_OUTBOX.into(), serde_json::to_value(&outbox)?);
                sender.record_revision = sender.record_revision.next();
                sender.updated_commit = commit;
                write_task(&tx, &sender)?;
                authority.record_admission(&tx, commit)?;
                child_log(&tx, self, commit, 1)?;
                tx.commit()?;
                authority.materialized();
                Ok(outcome)
            },
            storage_failure,
        )
    }

    /// The other tasks one decision started for the same owner: the
    /// candidates for a child's team. Which of them are peers is the child
    /// runtime's call (it reads their frozen contracts); this is only the
    /// structural neighbourhood, oldest first.
    pub fn sibling_tasks(&self, task_id: EntityId) -> Result<Vec<TaskRecord>> {
        let task = self.external_task(task_id)?;
        let Some(step) = task.created_by_step_id else {
            return Ok(vec![]);
        };
        let conn = self.ledger.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT data FROM tasks \
             WHERE json_extract(data,'$.created_by_step_id') = ?1 AND task_id != ?2 \
             ORDER BY created_at, task_id",
        )?;
        let rows = stmt
            .query_map(params![step.to_string(), task_id.to_string()], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::new();
        for data in rows {
            let sibling: TaskRecord = serde_json::from_str(&data)?;
            if sibling.owner == task.owner && sibling.kind == task.kind {
                out.push(sibling);
            }
        }
        Ok(out)
    }

    /// The endpoint took the delivered messages. The intent rows become
    /// settled: the message was processed, not merely written.
    pub fn consume_child_dialogue(
        &self,
        task_id: EntityId,
        intent_ids: &[EntityId],
    ) -> Result<usize> {
        if intent_ids.is_empty() {
            return Ok(0);
        }
        let pending = self.pending_child_dialogue(task_id)?;
        if !pending.iter().any(|delivery| intent_ids.contains(&delivery.intent_id)) { return Ok(0); }
        let authority = self.reserve_task_control(task_id, "dialogue-consume", &serde_json::json!({
            "kind":"native.dialogue_consume", "task_id":task_id, "intent_ids":intent_ids,
        }))?;
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                authority.check(&tx, self.capabilities.incarnation, None)?;
                self.check_dispatch_owner(&tx)?;
                let Some(mut task) = read_task(&tx, task_id)? else {
                    return Ok(0);
                };
                let mut inbox: Vec<DialogueDelivery> = match task.memos.remove(DIALOGUE_INBOX) {
                    Some(value) => serde_json::from_value(value)?,
                    None => Vec::new(),
                };
                let before = inbox.len();
                inbox.retain(|delivery| !intent_ids.contains(&delivery.intent_id));
                if inbox.len() == before {
                    return Ok(0);
                }
                task.memos
                    .insert(DIALOGUE_INBOX.into(), serde_json::to_value(&inbox)?);
                task.record_revision = task.record_revision.next();
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                task.updated_commit = commit;
                write_task(&tx, &task)?;
                authority.record_admission(&tx, commit)?;
                child_log(&tx, self, commit, 1)?;
                for intent_id in intent_ids {
                    tx.execute(
                        "UPDATE subject_intents SET state='settled',updated_seq=?2 \
                         WHERE intent_id=?1 AND kind='dialogue' AND state IN ('claimed','ready')",
                        params![intent_id.to_string(), seq.0 as i64],
                    )?;
                }
                tx.commit()?;
                authority.materialized();
                Ok(before - inbox.len())
            },
            storage_failure,
        )
    }

    /// Recover only finite native work. Old unbound running delegations are
    /// quarantined as pending/parked; their raw input and effects stay intact.
    pub fn recover_native_tasks(&self) -> Result<usize> {
        let NativeRecoveryPlan { snapshot, positions } = {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction()?;
            self.native_recovery_plan(&tx)?
        };
        if snapshot.selected.is_empty() { return Ok(0); }
        let frozen = serde_json::to_value(&snapshot)?;
        let key = format!("native-recovery/{}", Digest::blake3(&serde_json::to_vec(&frozen)?));
        let authority = self.reserve_task_batch_admission(positions, key, &serde_json::json!({
            "kind":"native.recover_batch", "snapshot":frozen,
        }))?;
        authority.with_mutation(&self.ledger, || self.apply_native_recovery(&frozen, &authority), storage_failure)
    }

    pub(crate) fn apply_native_recovery(
        &self, frozen: &serde_json::Value, authority: &crate::authority::AuthorityReservation,
    ) -> Result<usize> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        authority.check(&tx, self.capabilities.incarnation, None)?;
        if !authority.is_recovery() { self.check_dispatch_owner(&tx)?; }
        let NativeRecoveryPlan { snapshot: current, .. } = self.native_recovery_plan(&tx)?;
        ensure!(&serde_json::to_value(&current)? == frozen,
            "native recovery scan changed after its atomic batch was prepared");
        let selected: HashSet<_> = current.selected.into_iter().collect();
        let commit = CommitRef::new(self.ledger.ledger_id(), self.ledger.allocate_seq(&tx)?);
        let mut changed = 0;
        for (_, mut task) in current.candidates {
            if !selected.contains(&task.task_id) { continue; }
            task.state = TaskState::Pending { checkpoint_ref: pending_checkpoint(&task.state) };
            task.record_revision = task.record_revision.next();
            if memo_flag(&task, NATIVE_CHILD) {
                task.memos.insert(NATIVE_RECOVERY.into(), true.into());
                task.dispatch_eligibility = if task.abort_request.is_some() {
                    parked(task.task_id, "cancel_requested", None)
                } else if current.inactive_owners.contains(&task.task_id) {
                    parked(task.task_id, "owner_inactive", None)
                } else { DispatchEligibility::Ready };
            } else {
                task.memos.insert(NATIVE_PARK.into(), "legacy_unbound".into());
                task.dispatch_eligibility = parked(task.task_id, "legacy_unbound", None);
            }
            task.updated_commit = commit;
            write_task(&tx, &task)?;
            changed += 1;
        }
        authority.record_admission(&tx, commit)?;
        child_log(&tx, self, commit, changed as i64)?;
        tx.commit()?;
        authority.materialized();
        Ok(changed)
    }

    /// A fork never transfers pending execution, so an unfinished task of an
    /// ancestor branch can neither run nor answer any more. Those without an
    /// open operation are cancelled in the ordinary form, which the subject and
    /// the UI read as a definite answer; operations that ended keep their own
    /// outcome. A task with an open operation keeps its record: what that
    /// operation did is a separate, possibly unknown fact. So does a task whose
    /// revision an unreconciled control action already decided. Returns the
    /// tasks as they were.
    pub fn cancel_abandoned_native_tasks(&self) -> Result<Vec<TaskRecord>> {
        const BATCH: usize = 64;
        let subjects: Vec<String> = {
            let conn = self.ledger.conn.lock();
            conn.prepare("SELECT agent_id FROM subject_branch_heads")?
                .query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        let mut held = HashSet::new();
        for subject in subjects { held.extend(self.reconciling_positions(subject.parse()?)?); }
        let mut cancelled = Vec::new();
        loop {
            let (head, abandoned) = {
                let conn = self.ledger.conn.lock();
                abandoned_tasks(&conn, &held, BATCH)?
            };
            let Some(head) = head else { return Ok(cancelled); };
            let positions = abandoned.iter().map(|task| (head.clone(), crate::authority::AdmissionPosition {
                aliases: vec![crate::authority::task_revision_position(task),
                    crate::authority::task_authority_position(task)],
                expected_tasks: vec![task.clone()],
                ..Default::default()
            })).collect();
            let frozen = serde_json::json!({"kind":"native.cancel_abandoned",
                "branch_id":head.branch_id, "selected":abandoned});
            let key = format!("native-abandoned/{}", Digest::blake3(&serde_json::to_vec(&frozen)?));
            let authority = self.reserve_task_batch_admission(positions, key, &frozen)?;
            authority.with_mutation(&self.ledger, || -> Result<()> {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                authority.check(&tx, self.capabilities.incarnation, Some(head.agent_id))?;
                self.check_dispatch_owner(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), self.ledger.allocate_seq(&tx)?);
                for mut task in abandoned.clone() {
                    ensure!(!task_has_open_operation(&tx, task.task_id)?, "abandoned task armed an operation");
                    task.state = TaskState::Pending { checkpoint_ref: pending_checkpoint(&task.state) };
                    task.task_revision = task.task_revision.next();
                    task.record_revision = task.record_revision.next();
                    task.abort_request = Some(AbortRequest {
                        cancel_id: EntityId::new(), decision_ref: EntityId(head.branch_id.0),
                        requested_commit: commit, reason: "branch_superseded".into(),
                        scope: AbortScope::Task,
                    });
                    task.memos.insert(NATIVE_PARK.into(), "cancel_requested".into());
                    task.dispatch_eligibility = parked(task.task_id, "cancel_requested", None);
                    task.updated_commit = commit;
                    write_task(&tx, &task)?;
                }
                authority.record_admission(&tx, commit)?;
                child_log(&tx, self, commit, abandoned.len() as i64)?;
                tx.commit()?;
                authority.materialized();
                Ok(())
            }, storage_failure)?;
            cancelled.extend(abandoned);
        }
    }

    fn native_recovery_plan(&self, tx: &Transaction<'_>) -> Result<NativeRecoveryPlan> {
        let mut snapshot = NativeRecoverySnapshot {
            candidates: Vec::new(), heads: BTreeMap::new(), authority_tasks: BTreeMap::new(),
            selected: Vec::new(), inactive_owners: BTreeSet::new(),
        };
        let mut positions = Vec::new();
        let mut after = String::new();
        loop {
            let tasks = read_recovery_candidates_tx(tx, &after)?;
            if tasks.is_empty() { break; }
            for (key, task) in tasks {
                ensure!(task.task_id.to_string() == key, "recovery task identity mismatch");
                after = key.clone();
                let head = read_head(tx, task.agent_id)?;
                // Cancellation, including an inactive ancestor, survives as
                // parked cleanup. A retained parent branch remains untouched.
                if task_in_current_branch(tx, &task, &head)? {
                    let (head, position) = self.task_recovery_position_tx(tx, &task, String::new())?;
                    if !task_owner_active(tx, &task, &head)? {
                        snapshot.inactive_owners.insert(task.task_id);
                    }
                    for expected in &position.expected_tasks {
                        snapshot.authority_tasks.insert(expected.task_id, expected.clone());
                    }
                    positions.push((head, position));
                    snapshot.selected.push(task.task_id);
                }
                snapshot.heads.insert(task.agent_id, head);
                snapshot.candidates.push((key, task));
            }
        }
        Ok(NativeRecoveryPlan { snapshot, positions })
    }

    /// Read one durable task record without claiming it. Returns `None` for
    /// an unknown id instead of a storage error.
    pub fn get_task(&self, id: EntityId) -> Result<Option<TaskRecord>> {
        let conn = self.ledger.conn.lock();
        read_task(&conn, id)
    }

    /// One bounded page of dispatchable work strictly after `after`, ordered by
    /// the same stable key as recovery. `after` is a scan position, not a
    /// completion watermark: callers wrap to the beginning when a page is short.
    pub fn native_task_candidates_after(
        &self,
        after: Option<(&str, EntityId)>,
        limit: usize,
    ) -> Result<Vec<(String, TaskRecord)>> {
        let conn = self.ledger.conn.lock();
        read_candidates_tx(&conn, after, limit)
    }

    /// Model children that are armed or queued but have no live worker yet.
    /// Their budget reservation is durable, so an interactive step that must
    /// run ahead of background self-modification has to reach them too: a
    /// yield that only walks in-flight workers leaves these parked in front of
    /// the interactive request. Queries eligible pending unyielded model
    /// children directly in SQL and caps total inspected rows so unrelated
    /// task backlogs cannot stall interactive turns.
    pub fn queued_model_child_ids(&self, limit: usize) -> Result<Vec<EntityId>> {
        self.active_model_child_ids_after(None, limit).map(|(ids, _)| ids)
    }

    /// Bounded scan over active (`pending` or `running`) unyielded model
    /// children, inspecting at most `limit.min(256)` rows per call and
    /// returning a continuation cursor when more matching rows may remain.
    /// Covering `running` closes the claim-to-worker-registration gap, while
    /// checking owner/abort/eligibility excludes inactive or revoked tasks.
    pub fn active_model_child_ids_after(
        &self,
        after: Option<(&str, EntityId)>,
        limit: usize,
    ) -> Result<ActiveModelChildPage> {
        if limit == 0 { return Ok((Vec::new(), None)); }
        let conn = self.ledger.conn.lock();
        read_active_model_children_tx(&conn, after, limit)
    }

    /// Last dispatchable candidate in scan order. A dispatcher records it when
    /// a round starts so continuously arriving later work cannot postpone the
    /// wrap past older tasks that become eligible meanwhile.
    pub fn native_task_scan_upper(&self) -> Result<Option<(String, EntityId)>> {
        let conn = self.ledger.conn.lock();
        read_scan_upper_tx(&conn)
    }

    /// Park is a durable, diagnosable non-terminal state. A missing definition,
    /// handler failure, cancellation race or unknown effect never becomes success.
    pub fn park_native_task(
        &self,
        task_id: EntityId,
        expected_revision: RecordRevision,
        reason: &str,
        detail: &str,
        retryable: bool,
    ) -> Result<bool> {
        {
            let conn = self.ledger.conn.lock();
            let Some(task) = read_task(&conn, task_id)? else { return Ok(false); };
            let head = read_head(&conn, task.agent_id)?;
            if task.kind == "subject_root" || task.is_terminal()
                || matches!(task.state, TaskState::Completing { .. })
                || task.record_revision != expected_revision || !task_owner_active(&conn, &task, &head)?
                || already_parked(&task, reason, retryable)
            { return Ok(false); }
        }
        // 同步 T2 已有持久 claim。仅在准入前重读主体头和祖先，每次仍须消费原修订。
        // 获选后的授权、持有者检查和实际写入都不能重试。
        let mut retries = 3;
        loop {
            if !self.has_commit_authority() {
                return self.apply_native_park(self.reserve_authority()?, task_id, expected_revision, reason, detail, retryable);
            }
            let key = park_position(task_id, expected_revision);
            let (head, position) = self.task_admission_position(task_id, key)?;
            if position.expected_tasks.first().is_none_or(|task| task.record_revision != expected_revision) {
                return Ok(false);
            }
            let authority = match self.try_reserve_admission(&head, position, &serde_json::json!({
                "kind":"native.park", "task_id":task_id, "expected_revision":expected_revision,
                "reason":reason, "detail":detail, "retryable":retryable,
            }), Some(task_id)) {
                Ok(Some(authority)) => authority,
                Ok(None) => return Ok(false),
                Err(error) if retries > 0 && park_preparation_changed(&error, head.agent_id, task_id) => {
                    retries -= 1;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let local = authority.grant().is_none();
            match self.apply_native_park(authority, task_id, expected_revision, reason, detail, retryable) {
                Err(error) if local && retries > 0 && error.downcast_ref::<ShenkoError>()
                    .is_some_and(|e| e.is_control_preparation_changed_for(head.agent_id)) => retries -= 1,
                result => return result,
            }
        }
    }

    fn apply_native_park(
        &self, authority: crate::authority::AuthorityReservation, task_id: EntityId,
        expected_revision: RecordRevision, reason: &str, detail: &str, retryable: bool,
    ) -> Result<bool> {
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let checked = authority.check_read_set(&tx, self.capabilities.incarnation, None, Some(task_id));
                if let Err(ShenkoError::ControlPreparationChanged {
                    record: shenko_types::error::ControlPreparationRecord::Task, record_id, ..
                }) = &checked {
                    self.check_dispatch_owner(&tx)?;
                    if *record_id == task_id && authority.grant().is_none() && !authority.is_recovery() {
                        return Ok(false);
                    }
                }
                checked?;
                self.check_dispatch_owner(&tx)?;
                let Some(mut task) = read_task(&tx, task_id)? else {
                    return Ok(false);
                };
                // The continuous subject owns its own root lifecycle. A
                // finite-child scan or a stale caller cannot park that root.
                if task.kind == "subject_root"
                    || task.is_terminal()
                    || matches!(task.state, TaskState::Completing { .. })
                    || task.record_revision != expected_revision
                {
                    return Ok(false);
                }
                if already_parked(&task, reason, retryable) {
                    return Ok(false);
                }
                let delay = if reason == RECONCILING && park_reason(&task) == Some(reason) {
                    next_reconcile_delay(&task)
                } else {
                    1
                };
                task.state = TaskState::Pending {
                    checkpoint_ref: pending_checkpoint(&task.state),
                };
                task.record_revision = task.record_revision.next();
                task.memos
                    .insert(NATIVE_PARK.into(), serde_json::Value::String(reason.into()));
                let detail: String = detail.chars().take(600).collect();
                task.memos.insert(
                    "native_diagnostic".into(),
                    serde_json::json!({"reason":reason,"detail":detail,"retry_after_secs":retryable.then_some(delay)}),
                );
                if memo_uuid(&task, NATIVE_OPERATION_ID).is_some() {
                    task.memos.insert(NATIVE_RECOVERY.into(), true.into());
                }
                let until = retryable.then(|| chrono::Utc::now() + chrono::Duration::seconds(delay));
                task.dispatch_eligibility = parked(task_id, reason, until);
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                task.updated_commit = commit;
                write_task(&tx, &task)?;
                authority.record_admission(&tx, commit)?;
                child_log(&tx, self, commit, 1)?;
                tx.commit()?;
                authority.materialized();
                Ok(true)
            },
            storage_failure,
        )
    }

    /// Atomically bind a registered implementation and create a fresh invocation.
    /// Recovery settlement gets no T1 authority; a missing armed record is the
    /// only case where the same stable operation identity may be admitted again.
    pub fn claim_native_task(
        &self,
        task_id: EntityId,
        implementation: ImplementationRef,
        settlement_only: bool,
    ) -> Result<Option<NativeTaskClaim>> {
        {
            let conn = self.ledger.conn.lock();
            let Some(task) = read_task(&conn, task_id)? else { return Ok(None); };
            let head = read_head(&conn, task.agent_id)?;
            if task.is_terminal() || task.abort_request.is_some()
                || !matches!(task.state, TaskState::Pending { .. })
                || task.memos.contains_key(COGNITION_IMPORTED)
                || !task.memos.contains_key(NATIVE_INPUT)
                || head.mode != SubjectMode::Active || !task_owner_active(&conn, &task, &head)?
            { return Ok(None); }
            let operation_id = native_claim_ids(&task).0;
            let exists = operation_exists(&conn, operation_id)?;
            if settlement_only {
                ensure!(memo_flag(&task, NATIVE_RECOVERY) && exists, "settlement_requires_original_operation");
            } else if (memo_flag(&task, NATIVE_RECOVERY) && exists)
                || !(matches!(task.dispatch_eligibility, DispatchEligibility::Ready)
                    || (matches!(task.dispatch_eligibility, DispatchEligibility::Parked { .. })
                        && matches!(park_reason(&task), Some("handler_unavailable" | "implementation_unavailable" | "handler_failed" | "reconciling"))))
            { return Ok(None); }
            if !memo_flag(&task, NATIVE_CHILD) {
                ensure!(task.implementation_ref.may_start_with(&implementation), "native_implementation_changed_since_offer");
            }
            if memo_flag(&task, NATIVE_CHILD) {
                ensure!(task.implementation_ref.same_implementation(&implementation),
                    "native_implementation_unavailable");
            }
        }
        if !settlement_only && self.canonical_native_claim_applicable(task_id)? {
            return self.canonical_native_claim(task_id, implementation).map_err(Into::into);
        }
        let authority = self.reserve_task_control(task_id, "claim", &serde_json::json!({
            "kind":"native.claim", "task_id":task_id, "implementation":implementation,
            "settlement_only":settlement_only,
        }))?;
        let claimed = authority.with_mutation(&self.ledger,
            || self.apply_native_claim(task_id, &implementation, settlement_only, &authority), storage_failure)?;
        Ok(claimed.and_then(|(claim, replayed)| (!replayed).then_some(claim)))
    }

    /// The claim and whether its admission had been recorded before. A start
    /// that finishes a chosen claim has no dispatcher yet; the claimed task is
    /// then recovered like any other one its process left running.
    pub(crate) fn apply_native_claim(
        &self, task_id: EntityId, implementation: &ImplementationRef, settlement_only: bool,
        authority: &crate::authority::AuthorityReservation,
    ) -> Result<Option<(NativeTaskClaim, bool)>> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        authority.check(&tx, self.capabilities.incarnation, None)?;
        if !authority.is_recovery() { self.check_dispatch_owner(&tx)?; }
        let Some(claim) = self.claim_native_task_tx(&tx, task_id, implementation, settlement_only)? else {
            return Ok(None);
        };
        let replayed = authority.record_admission(&tx, claim.task.updated_commit)?;
        tx.commit()?;
        authority.materialized();
        Ok(Some((claim, replayed)))
    }

    /// The claim CAS itself, usable inside an existing immediate transaction.
    /// A model child's tool call needs its subtask created and claimed in ONE
    /// atomic step: a separately inserted task could be taken by the general
    /// dispatcher before the child claimed it.
    fn claim_native_task_tx(
        &self,
        tx: &Transaction<'_>,
        task_id: EntityId,
        implementation: &ImplementationRef,
        settlement_only: bool,
    ) -> Result<Option<NativeTaskClaim>> {
        let Some(mut task) = read_task(tx, task_id)? else {
            return Ok(None);
        };
        if task.memos.contains_key(COGNITION_IMPORTED) {
            // Replication is not a continuation decision. This fence
            // covers fresh execution and settlement/reconciliation.
            return Ok(None);
        }
        if task.is_terminal()
            || task.abort_request.is_some()
            || !matches!(task.state, TaskState::Pending { .. })
            || !task.memos.contains_key(NATIVE_INPUT)
        {
            return Ok(None);
        }
        if !memo_flag(&task, NATIVE_CHILD) {
            ensure!(task.implementation_ref.may_start_with(implementation), "native_implementation_changed_since_offer");
        }
        if memo_flag(&task, NATIVE_CHILD) {
            ensure!(
                task.implementation_ref.same_implementation(implementation),
                "native_implementation_unavailable"
            );
        }
        let bound_implementation = if memo_flag(&task, NATIVE_CHILD) {
            task.implementation_ref.clone()
        } else {
            (*implementation).clone()
        };
        let (operation_id, result_id, invocation_id) = native_claim_ids(&task);
        let operation_exists = operation_exists(tx, operation_id)?;
        let recovery = memo_flag(&task, NATIVE_RECOVERY);
        if settlement_only {
            ensure!(
                recovery && operation_exists,
                "settlement_requires_original_operation"
            );
        } else {
            let eligible = match &task.dispatch_eligibility {
                DispatchEligibility::Ready => true,
                DispatchEligibility::Parked { .. } => matches!(
                    park_reason(&task),
                    Some("handler_unavailable" | "implementation_unavailable" | "handler_failed" | "reconciling")
                ),
                DispatchEligibility::Blocked { .. } => false,
            };
            if !eligible || (recovery && operation_exists) {
                return Ok(None);
            }
        }
        let head = read_head(tx, task.agent_id)?;
        // A subject-only pause closes new claims, not evidence from
        // work that was admitted before the boundary.
        if head.mode != SubjectMode::Active {
            return Ok(None);
        }
        ensure_owner_active(tx, &task, &head)?;
        if task.owner
            != (TaskOwner::Conversation {
                id: task.conversation_id,
            })
        {
            ensure!(
                !task.background,
                "background_task_must_be_conversation_owned"
            );
        }

        let old_revision = task.record_revision;
        let checkpoint = pending_checkpoint(&task.state);
        let seq = self.ledger.allocate_seq(tx)?;
        let commit = CommitRef::new(self.ledger.ledger_id(), seq);
        let invocation = TaskInvocation {
            task_id,
            task_revision: task.task_revision,
            record_revision: old_revision.next(),
            invocation_id,
            epoch: head.controller_epoch,
            software_generation: head.software_generation.clone(),
            worker_id: self.capabilities.incarnation,
            node_id: self.ledger.ledger_id(),
        };
        task.state = TaskState::Running {
            checkpoint_ref: checkpoint,
            invocation_id,
            mode: RunMode::Run,
            epoch: head.controller_epoch,
        };
        task.record_revision = old_revision.next();
        task.updated_commit = commit;
        task.first_run_at.get_or_insert_with(chrono::Utc::now);
        task.implementation_ref = bound_implementation.clone();
        if let Some(artifact) = self.retained_native_implementation(&bound_implementation)? {
            task.memos.insert(NATIVE_IMPLEMENTATION_ARTIFACT.into(), serde_json::to_value(artifact)?);
        }
        task.dispatch_eligibility = DispatchEligibility::Ready;
        task.memos.insert(NATIVE_CHILD.into(), true.into());
        task.memos.insert(
            NATIVE_OPERATION_ID.into(),
            serde_json::Value::String(operation_id.to_string()),
        );
        task.memos.insert(
            NATIVE_RESULT_ID.into(),
            serde_json::Value::String(result_id.to_string()),
        );
        task.memos.remove(NATIVE_PARK);
        task.memos.remove("native_diagnostic");
        let assignment = ExecutionAssignment {
            worker_id: invocation.worker_id,
            node_id: invocation.node_id,
            invocation_id,
            epoch: invocation.epoch,
            implementation_ref: bound_implementation,
            assigned_commit: commit,
        };
        task.memos
            .insert(NATIVE_ASSIGNMENT.into(), serde_json::to_value(&assignment)?);
        if settlement_only {
            task.memos
                .insert(NATIVE_SETTLEMENT_ONLY.into(), true.into());
        } else {
            task.memos.remove(NATIVE_SETTLEMENT_ONLY);
        }
        write_task(tx, &task)?;
        child_log(tx, self, commit, 1)?;
        Ok(Some(NativeTaskClaim {
            task,
            invocation,
            operation_id,
            result_id,
            software_generation: head.software_generation,
            settlement_only,
        }))
    }

    /// Create and claim one durable native subtask for a model child's tool
    /// call, in a single immediate transaction.
    ///
    /// The subtask is owned by the finite parent child task, so the existing
    /// owner chain, cancellation scope, completion and T2 rules apply
    /// unchanged: a cancelled parent fences the call, and the tool's own
    /// operation/attempt/evidence stay on the same ledger. The tool's frozen
    /// input object must already be sealed in CAS.
    ///
    /// The caller supplies the deterministic subtask id. An existing record
    /// with that id is never re-created: the caller reads its durable result
    /// instead, so one tool call is never executed twice.
    pub fn claim_child_tool_task(
        &self,
        parent: &TaskRecord,
        tool_task_id: EntityId,
        kind: &str,
        definition_version: u32,
        input_ref: ObjectRef,
        implementation: ImplementationRef,
    ) -> Result<Option<NativeTaskClaim>> {
        if self.get_task(tool_task_id)?.is_some() { return Ok(None); }
        let (head, mut position) = self.task_admission_position(parent.task_id,
            format!("task/{tool_task_id}/create"))?;
        // A call spends the balance of the nearest model child above it: the
        // parent itself, or the child whose shell made the call. The call
        // consumes that child's revision at the authority source as well as
        // locally, so siblings cannot both reserve against the same balance.
        // Every other task in the chain is only read.
        let payer = position.expected_tasks.iter()
            .position(|task| task.kind == crate::external::MODEL_CHILD_KIND)
            .map(|index| (index, position.expected_tasks[index].task_id));
        if let Some((_, payer)) = payer
            && let Some(refusal) = self.model_child_tool_refusal(payer, tool_task_id)?
        {
            return Err(refusal.into());
        }
        let current_parent = position.expected_tasks.first().context("tool parent missing")?;
        ensure!(current_parent.task_revision == parent.task_revision
            && current_parent.record_revision == parent.record_revision
            && current_parent.abort_request.is_none() && !current_parent.is_terminal(), "stale_child_tool_parent");
        position.reads.splice(0..0, std::mem::take(&mut position.aliases));
        if let Some((index, _)) = payer {
            position.aliases.push(position.reads.remove(index));
        }
        let authority = self.reserve_admission(&head, position, &serde_json::json!({
            "kind":"native.child_tool_claim", "parent":parent, "task_id":tool_task_id,
            "task_kind":kind, "definition_version":definition_version,
            "input_ref":input_ref, "implementation":implementation,
        }))?;
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                authority.check(&tx, self.capabilities.incarnation, None)?;
                self.check_dispatch_owner(&tx)?;
                let Some(current_parent) = read_task(&tx, parent.task_id)? else {
                    return Ok(None);
                };
                ensure!(
                    current_parent.abort_request.is_none() && !current_parent.is_terminal(),
                    "child_tool_parent_inactive"
                );
                ensure!(
                    current_parent.task_revision == parent.task_revision
                        && current_parent.record_revision == parent.record_revision,
                    "stale_child_tool_parent"
                );
                if read_task(&tx, tool_task_id)?.is_some() {
                    // The call already exists durably. Its result is read
                    // instead of running the tool a second time.
                    return Ok(None);
                }
                let head = read_head(&tx, current_parent.agent_id)?;
                ensure!(head.mode == SubjectMode::Active, "child_tool_parent_inactive");
                ensure_owner_active(&tx, &current_parent, &head)?;
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                if let Some((_, payer)) = payer {
                    let mut child = read_task(&tx, payer)?.context("model child task missing")?;
                    let budget = self.model_child_budget(&child)?;
                    let mut gross = self.model_child_gross_budget_usage_tx(&tx, &child)?;
                    let mut effective = self.model_child_budget_usage_tx(&tx, &child)?;
                    let (tokens, calls) = self.model_child_tool_charge(kind, &input_ref)?;
                    let refusal = effective.charge(&budget, tokens, calls).err();
                    if refusal.is_none() {
                        gross.reserved_tokens = gross
                            .reserved_tokens
                            .checked_add(tokens)
                            .context("model child token reservation overflow")?;
                        gross.reserved_tool_calls = gross
                            .reserved_tool_calls
                            .checked_add(calls)
                            .context("model child tool reservation overflow")?;
                    }
                    child.record_revision = RecordRevision(child.record_revision.0 + 1);
                    child.updated_commit = commit;
                    child.memos.insert(crate::model_child_budget::BUDGET_USAGE.into(), serde_json::to_value(&gross)?);
                    if let Some(refusal) = &refusal {
                        let refusals = child.memos.entry(crate::model_child_budget::TOOL_REFUSALS)
                            .or_insert_with(|| serde_json::json!({}));
                        refusals.as_object_mut().context("invalid model child tool refusals")?
                            .insert(tool_task_id.to_string(), serde_json::to_value(refusal)?);
                    }
                    write_task(&tx, &child)?;
                    if let Some(refusal) = refusal {
                        // Refusal is durable feedback for this exact call; a
                        // restart neither dispatches it nor calls it Unknown.
                        child_log(&tx, self, commit, 1)?;
                        authority.record_admission(&tx, commit)?;
                        tx.commit()?;
                        authority.materialized();
                        return Err(refusal.into());
                    }
                }
                let task = TaskRecord {
                    record_schema_version: 1,
                    task_id: tool_task_id,
                    task_revision: TaskRevision(0),
                    record_revision: RecordRevision(0),
                    agent_id: current_parent.agent_id,
                    conversation_id: current_parent.conversation_id,
                    owner: TaskOwner::Task {
                        id: current_parent.task_id,
                    },
                    background: false,
                    kind: kind.to_string(),
                    definition_version,
                    implementation_ref: implementation.clone(),
                    input_ref,
                    state: TaskState::Pending {
                        checkpoint_ref: None,
                    },
                    abort_request: None,
                    memos: serde_json::Map::from_iter([
                        ("subject_branch_id".into(), serde_json::json!(head.branch_id.0)),
                        (
                            NATIVE_INPUT.into(),
                            serde_json::Value::String("object".into()),
                        ),
                        (
                            "child_tool_parent".into(),
                            serde_json::json!(current_parent.task_id.to_string()),
                        ),
                    ]),
                    residual_case_ids: vec![],
                    created_by_step_id: current_parent.created_by_step_id,
                    dispatch_eligibility: DispatchEligibility::Ready,
                    no_progress_crashes: 0,
                    first_run_at: None,
                    terminal_at: None,
                    created_commit: commit,
                    updated_commit: commit,
                };
                insert_task(&tx, &task, commit)?;
                let claim =
                    self.claim_native_task_tx(&tx, tool_task_id, &implementation, false)?;
                let replayed = match &claim {
                    Some(claim) => authority.record_admission(&tx, claim.task.updated_commit)?,
                    None => false,
                };
                tx.commit()?;
                if claim.is_some() { authority.materialized(); }
                Ok(if replayed { None } else { claim })
            },
            storage_failure,
        )
    }

    /// Keep the answer to a tool call that had no installed tool, so no
    /// subtask exists for it. The child reads this same answer in every later
    /// step, also when the installed tools change again. The first answer stays.
    pub fn record_unexecuted_child_tool(&self, parent: &TaskRecord, tool_task_id: EntityId, answer: &serde_json::Value) -> Result<()> {
        let authority = self.reserve_task_control(parent.task_id, "unexecuted-tool", &serde_json::json!({
            "kind":"native.unexecuted_tool", "parent_id":parent.task_id, "task_id":tool_task_id, "answer":answer,
        }))?;
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                authority.check(&tx, self.capabilities.incarnation, None)?;
                self.check_dispatch_owner(&tx)?;
                let mut task = read_task(&tx, parent.task_id)?.context("tool parent missing")?;
                ensure!(task.task_revision == parent.task_revision && task.abort_request.is_none() && !task.is_terminal(),
                    "child_tool_parent_inactive");
                let answers = task.memos.entry(crate::model_child_budget::UNEXECUTED_TOOLS)
                    .or_insert_with(|| serde_json::json!({}))
                    .as_object_mut().context("invalid unexecuted tool answers")?;
                if answers.contains_key(&tool_task_id.to_string()) { return Ok(()); }
                answers.insert(tool_task_id.to_string(), answer.clone());
                task.record_revision = task.record_revision.next();
                let commit = CommitRef::new(self.ledger.ledger_id(), self.ledger.allocate_seq(&tx)?);
                task.updated_commit = commit;
                write_task(&tx, &task)?;
                authority.record_admission(&tx, commit)?;
                child_log(&tx, self, commit, 1)?;
                tx.commit()?;
                authority.materialized();
                Ok(())
            },
            storage_failure,
        )
    }

    /// Admit a fresh native task durably outside a subject S1 decision.
    ///
    /// This is the same task ledger dispatch already scans — no second
    /// queue. Callers that produce deterministic work ids (Playground
    /// backend actions keyed by (artifact_id, request_id)) get either the
    /// inserted task or the stored task back; dedup/conflict semantics on
    /// the stored input belong to the caller, which reads the returned
    /// record. The frozen input object must already be sealed in CAS, the
    /// owning subject head must exist, and the record must be a Pending,
    /// Ready native task. The input event commits in the SAME transaction,
    /// before any accepted response. Claims still require the dispatcher
    /// owner; admission alone never authorizes a guest/process effect.
    /// Returns `Some(existing)` when the id is already committed with the same
    /// sealed input; a committed id never loses to a later binding or handler
    /// availability check. A committed id with a DIFFERENT sealed input is a
    /// conflict — deterministic task ids must never admit divergent inputs.
    /// Typed validation (record shape, canonical event JSON, CAS digest,
    /// target head existence) runs BEFORE the mutation gate so an invalid
    /// admission can never poison the writer incarnation.
    pub fn admit_native_task(&self, task: &TaskRecord, input_event: &shenko_types::store::RawInboxEvent) -> Result<Option<TaskRecord>> {
        ensure!(
            matches!(task.state, TaskState::Pending { .. })
                && matches!(task.dispatch_eligibility, DispatchEligibility::Ready)
                && task.abort_request.is_none()
                && task.record_revision == RecordRevision(0)
                && task.task_revision == TaskRevision(0)
                && task.memos.contains_key(NATIVE_INPUT)
                && task.memos.contains_key("intent_id")
                && !task.memos.contains_key(NATIVE_CHILD)
                && input_event.agent_id == task.agent_id
                && !input_event.kind.is_empty()
                && !input_event.source.is_empty(),
            "native_task_not_admissible"
        );
        // Canonical event JSON is validated BEFORE the writer is claimed:
        // malformed payload_json would otherwise abort the mutation closure
        // inside the transaction and be misclassified as storage failure.
        let event: serde_json::Value = serde_json::from_str(&input_event.payload_json)
            .map_err(|_| shenko_types::error::ShenkoError::conflict(
                "native admission input payload must be a complete canonical event JSON"))?;
        crate::external::validate_original_event(
            input_event.event_id, &input_event.kind, &input_event.source, &event)?;
        // The frozen input object is part of admission: a task whose CAS
        // input cannot be resolved would die parked as input_unavailable.
        // Digest and declared length are verified BEFORE the object is ever
        // trusted (read_object already refuses digest path traversal).
        let bytes = self.cas.read_object(&task.input_ref.digest)?;
        ensure!(
            bytes.len() as u64 == task.input_ref.bytes
                && Digest::blake3(&bytes) == task.input_ref.digest,
            "native_input_object_mismatch"
        );
        // Target subject head existence is validated on the read path too:
        // missing head is a typed rejection, not a transaction failure.
        {
            let conn = self.ledger.conn.lock();
            read_head(&conn, task.agent_id)?;
            let event_exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM inbox_events WHERE event_id=?1)",
                [input_event.event_id.to_string()], |row| row.get(0),
            )?;
            if event_exists && read_task(&conn, task.task_id)?.is_none() {
                return Err(shenko_types::error::ShenkoError::conflict(
                    "native admission event identity already committed").into());
            }
        }
        if let Some(existing) = self.get_task(task.task_id)? {
            ensure!(existing.input_ref.digest == task.input_ref.digest
                && existing.input_ref.bytes == task.input_ref.bytes && existing.agent_id == task.agent_id,
                "native task identity already committed with different input");
            return Ok(Some(existing));
        }
        let (head, _) = self.load_subject(task.agent_id)?;
        let authority = self.reserve_admission(&head, crate::authority::AdmissionPosition {
            key: format!("task/{}/create", task.task_id), ..Default::default()
        }, &serde_json::json!({"kind":"native.admit", "task":task, "input_event":{
            "event_id":input_event.event_id, "agent_id":input_event.agent_id,
            "kind":input_event.kind, "source":input_event.source, "payload_json":input_event.payload_json,
            "received_at_ms":input_event.received_at_ms,
        }}))?;
        authority.with_mutation(&self.ledger, || self.try_admit_native_task(task, input_event, &authority), storage_failure)
    }

    fn try_admit_native_task(&self, task: &TaskRecord, input_event: &shenko_types::store::RawInboxEvent,
        authority: &crate::authority::AuthorityReservation,
    ) -> Result<Option<TaskRecord>> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = read_task(&tx, task.task_id)? {
            // The committed id wins unconditionally: identical sealed input is
            // a replay of the original admission, a different one is a
            // cross-node/payload conflict — never a silent false ACK.
            if existing.input_ref.digest != task.input_ref.digest
                || existing.input_ref.bytes != task.input_ref.bytes
                || existing.agent_id != task.agent_id
            {
                return Err(shenko_types::error::ShenkoError::conflict(
                    "native task identity already committed with different input").into());
            }
            tx.commit()?;
            return Ok(Some(existing));
        }
        // The subject head must exist or this task would be undispatchable
        // forever: claims resolve the owner chain against the live head.
        let head = read_head(&tx, task.agent_id)?;
        // Repeat under BEGIN IMMEDIATE: a competing event admission may have
        // won since preflight. A reused caller identity is not disk failure
        // and MUST NOT close the writer incarnation.
        let event_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM inbox_events WHERE event_id=?1)",
            [input_event.event_id.to_string()], |row| row.get(0),
        )?;
        if event_exists {
            return Err(shenko_types::error::ShenkoError::conflict(
                "native admission event identity already committed").into());
        }
        authority.check(&tx, self.capabilities.incarnation, Some(task.agent_id))?;
        let seq = self.ledger.allocate_seq(&tx)?;
        let commit = CommitRef::new(self.ledger.ledger_id(), seq);
        let mut admitted = task.clone();
        admitted.memos.insert("subject_branch_id".into(), serde_json::json!(head.branch_id.0));
        admitted.created_commit = commit;
        admitted.updated_commit = commit;
        tx.execute(
            "INSERT INTO tasks(task_id,record_revision,data,updated_commit_seq) VALUES(?1,?2,?3,?4)",
            params![
                admitted.task_id.to_string(),
                admitted.record_revision.0 as i64,
                serde_json::to_string(&admitted)?,
                seq.0 as i64,
            ],
        )?;
        tx.execute(
            "INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data) VALUES(?1,?2,?3,?4,0,?5)",
            params![input_event.event_id.to_string(), input_event.agent_id.to_string(),
                input_event.kind, input_event.source, input_event.payload_json],
        )?;
        authority.record_admission(&tx, commit)?;
        child_log(&tx, self, commit, 2)?;
        tx.commit()?;
        authority.materialized();
        Ok(None)
    }

    /// Durable cancellation fences the old task revision before any signal.
    /// Late E1 remains legal, but it cannot settle the cancelled task.
    pub fn request_native_cancellation(
        &self,
        task_id: EntityId,
        cancel_id: EntityId,
        decision_ref: EntityId,
        reason: &str,
        scope: AbortScope,
    ) -> Result<TaskCancellation> {
        // Unordered cancellation must select under the write transaction: a
        // concurrent reconciliation can park the task between E1 and cancel.
        // Ordered cancellation instead freezes its payload and read set in
        // one snapshot. Never refresh the selection after admission.
        let select = |tx: &Transaction<'_>| -> Result<_> {
            let target = read_task(tx, task_id)?.context("task_not_found")?;
            ensure!(target.task_id == task_id, "admission task identity mismatch");
            let head = read_head(tx, target.agent_id)?;
            ensure!(task_in_current_branch(tx, &target, &head)?, "cancellation target belongs to another branch");
            let mut summary = TaskCancellation::default();
            let mut selected = Vec::new();
            for task in collect_cancel_scope(tx, target.clone(), scope)? {
                if task.is_terminal() { summary.already_terminal.push(task.task_id); continue; }
                if task.abort_request.is_none() { selected.push(task); }
            }
            let position = if selected.is_empty() { None } else {
                Some(self.task_admission_position_tx(tx, &target, format!("task/{task_id}/cancel/{cancel_id}"))?)
            };
            Ok((position, selected, summary))
        };
        let (authority, frozen) = if self.has_commit_authority() {
            let (position, selected, summary) = {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction()?;
                select(&tx)?
            };
            let Some((head, mut position)) = position else { return Ok(summary); };
            for task in &selected {
                position.aliases.push(crate::authority::task_revision_position(task));
                position.aliases.push(crate::authority::task_authority_position(task));
                if !position.expected_tasks.iter().any(|expected| expected.task_id == task.task_id) {
                    position.expected_tasks.push(task.clone());
                }
            }
            let authority = self.reserve_admission(&head, position, &serde_json::json!({
                "kind":"native.cancel", "task_id":task_id, "cancel_id":cancel_id,
                "decision_ref":decision_ref, "reason":reason, "scope":scope, "selected":selected,
            }))?;
            (authority, Some((head.agent_id, selected, summary)))
        } else {
            let authority = self.reserve_authority()?;
            ensure!(!self.has_commit_authority(), "cancellation authority changed during reservation");
            (authority, None)
        };
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let (agent, selected, mut summary) = match frozen {
                    Some(plan) => plan,
                    None => {
                        let (position, selected, summary) = select(&tx)?;
                        let Some((head, _)) = position else { return Ok(summary); };
                        (head.agent_id, selected, summary)
                    }
                };
                authority.check(&tx, self.capabilities.incarnation, Some(agent))?;
                self.check_dispatch_owner(&tx)?;
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                for mut task in selected {
                    task.task_revision = task.task_revision.next();
                    task.record_revision = task.record_revision.next();
                    task.abort_request = Some(AbortRequest {
                        cancel_id,
                        decision_ref,
                        requested_commit: commit,
                        reason: reason.into(),
                        scope,
                    });
                    task.memos.insert(
                        NATIVE_PARK.into(),
                        serde_json::Value::String("cancel_requested".into()),
                    );
                    task.dispatch_eligibility = parked(task.task_id, "cancel_requested", None);
                    task.updated_commit = commit;
                    write_task(&tx, &task)?;
                    summary.cancelled.push(task.task_id);
                }
                authority.record_admission(&tx, commit)?;
                child_log(&tx, self, commit, summary.cancelled.len() as i64)?;
                tx.commit()?;
                authority.materialized();
                Ok(summary)
            },
            storage_failure,
        )
    }

    /// Ask one running native generation to yield at its next safe boundary.
    /// The task revision and invocation stay current so the original request
    /// can finish and record E1; only the mutable record revision advances.
    /// Repeated interactive inputs share the first request instead of stacking
    /// cancellations on the same generation.
    pub fn request_native_generation_yield(
        &self,
        task_id: EntityId,
        request_id: EntityId,
        reason: &str,
    ) -> Result<bool> {
        let reason: String = reason.chars().take(600).collect();
        for attempt in 0..3 {
            {
                let conn = self.ledger.conn.lock();
                let Some(task) = read_task(&conn, task_id)? else { return Ok(false); };
                let head = read_head(&conn, task.agent_id)?;
                if !yield_eligible_tx(&conn, &task, &head)? {
                    return Ok(false);
                }
            }
            let authority = match self.reserve_task_control(task_id, "generation-yield", &serde_json::json!({
                "kind":"native.generation_yield", "task_id":task_id,
                "request_id":request_id, "reason":reason,
            })) {
                Ok(authority) => authority,
                Err(error) if matches!(error, ShenkoError::Conflict(_)) => {
                    let conn = self.ledger.conn.lock();
                    let Some(task) = read_task(&conn, task_id)? else { return Ok(false); };
                    let head = read_head(&conn, task.agent_id)?;
                    if !yield_eligible_tx(&conn, &task, &head)? {
                        return Ok(false);
                    }
                    if attempt < 2 { continue; }
                    return Err(error.into());
                }
                Err(error) => return Err(error.into()),
            };
            let result = authority.with_mutation(
                &self.ledger,
                || {
                    let mut conn = self.ledger.conn.lock();
                    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    authority.check(&tx, self.capabilities.incarnation, None)?;
                    self.check_dispatch_owner(&tx)?;
                    let Some(mut task) = read_task(&tx, task_id)? else { return Ok(false); };
                    let head = read_head(&tx, task.agent_id)?;
                    if !yield_eligible_tx(&tx, &task, &head)? {
                        return Ok(false);
                    }
                    let seq = self.ledger.allocate_seq(&tx)?;
                    let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                    let checkpoint = task.updated_commit;
                    task.record_revision = task.record_revision.next();
                    task.memos.insert(
                        NATIVE_GENERATION_YIELD.into(),
                        serde_json::json!({
                            "request_id":request_id,
                            "reason":reason,
                            "checkpoint_commit":checkpoint,
                            "requested_commit":commit,
                        }),
                    );
                    task.updated_commit = commit;
                    write_task(&tx, &task)?;
                    authority.record_admission(&tx, commit)?;
                    child_log(&tx, self, commit, 1)?;
                    tx.commit()?;
                    authority.materialized();
                    Ok(true)
                },
                storage_failure,
            );
            match result {
                Ok(changed) => return Ok(changed),
                Err(error) if is_yield_conflict(&error) => {
                    let conn = self.ledger.conn.lock();
                    let Some(task) = read_task(&conn, task_id)? else { return Ok(false); };
                    let head = read_head(&conn, task.agent_id)?;
                    if !yield_eligible_tx(&conn, &task, &head)? {
                        return Ok(false);
                    }
                    if attempt < 2 { continue; }
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }

    /// The first durable generation-yield request for this task, if any.
    pub fn native_generation_yield_request(&self, task_id: EntityId) -> Result<Option<EntityId>> {
        let conn = self.ledger.conn.lock();
        let Some(task) = read_task(&conn, task_id)? else { return Ok(None); };
        let Some(request) = task.memos.get(NATIVE_GENERATION_YIELD) else { return Ok(None); };
        let request_id = request.get("request_id").and_then(|value| serde_json::from_value::<EntityId>(value.clone()).ok())
            .context("native generation yield request has no valid identity")?;
        Ok(Some(request_id))
    }

    /// The durable task checkpoint at which the generation yield was asked.
    /// Equal checkpoints across a continuation lineage prove no durable
    /// progress happened between interruptions.
    pub fn native_generation_yield_checkpoint(&self, task_id: EntityId) -> Result<Option<CommitRef>> {
        let conn = self.ledger.conn.lock();
        let Some(task) = read_task(&conn, task_id)? else { return Ok(None); };
        let Some(request) = task.memos.get(NATIVE_GENERATION_YIELD) else { return Ok(None); };
        Ok(request.get("checkpoint_commit")
            .and_then(|value| serde_json::from_value::<CommitRef>(value.clone()).ok()))
    }

    /// Bounded newest-first scan of tasks that carry a generation-yield
    /// request. Terminal tasks remain visible to the interrupt policy so a
    /// cancelled continuation lineage can be evaluated without replaying it.
    pub fn native_generation_yield_tasks(
        &self,
        agent_id: EntityId,
        limit: usize,
    ) -> Result<Vec<TaskRecord>> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn.prepare_cached(GENERATION_YIELD_TASKS_SQL)?;
        let rows = stmt
            .query_map(params![agent_id.to_string(), limit as i64], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|data| serde_json::from_str(&data).map_err(Into::into))
            .collect()
    }

    /// Whether started native subtasks still own effects for this task.
    /// Cancellation of a parent generation never revokes those effects.
    pub fn has_unfinished_native_children(&self, task_id: EntityId) -> Result<bool> {
        let conn = self.ledger.conn.lock();
        unfinished_children(&conn, task_id)
    }

    /// Recheck an armed, possibly queued inference at its actual send boundary.
    /// Record revision may have advanced at T1; invocation/task revision,
    /// controller generation and ownership are the authority, not the callback.
    pub fn native_invocation_current(&self, ctx: &TaskInvocation) -> Result<bool> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction()?;
        let Some(task) = read_task(&tx, ctx.task_id)? else { return Ok(false) };
        self.native_invocation_current_tx(&tx, &task, ctx)
    }

    /// One atomic dispatch commit per attempt, serialized with `request_native_cancellation`
    /// and owner/authority changes by the immediate write transaction. Exactly
    /// one caller can win `Won` for that attempt; later callers see `AlreadyCommitted` (the
    /// original send may be in flight and stays recoverable, never re-sent and
    /// never marked never-dispatched) and a cancelled/stale invocation is
    /// `Fenced` before that attempt's send exists. Separate model steps have
    /// separate attempts even while sharing one task invocation.
    pub fn commit_native_dispatch(
        &self,
        ctx: &TaskInvocation,
        operation_id: EntityId,
        attempt_id: EntityId,
    ) -> Result<NativeDispatchTransition> {
        let (operation, attempt) = {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction()?;
            let Some(task) = read_task(&tx, ctx.task_id)? else { return Ok(NativeDispatchTransition::Fenced); };
            let operation: OperationRecord = read_json(&tx,
                "SELECT data FROM operations WHERE operation_id=?1", operation_id)?.context("dispatch operation missing")?;
            let attempt: AttemptRecord = read_json(&tx,
                "SELECT data FROM attempts WHERE attempt_id=?1", attempt_id)?.context("dispatch attempt missing")?;
            ensure!(operation.operation_id == operation_id && operation.task_id == ctx.task_id
                && attempt.operation_id == operation_id && attempt.attempt_id == attempt_id
                && attempt.invocation_id == ctx.invocation_id && attempt.epoch == ctx.epoch,
                "dispatch operation/attempt belongs to another invocation");
            if has_native_dispatch(&task, ctx, operation_id, attempt_id)? {
                return Ok(NativeDispatchTransition::AlreadyCommitted);
            }
            if !self.native_invocation_current_tx(&tx, &task, ctx)? { return Ok(NativeDispatchTransition::Fenced); }
            if operation.state != OperationState::InFlight || attempt.dispatch_stage != AttemptDispatchStage::Armed
                || attempt.final_receipt_id.is_some() { return Ok(NativeDispatchTransition::Fenced); }
            (operation, attempt)
        };
        if self.has_commit_authority() {
            return self.canonical_native_dispatch(ctx, operation, attempt).map_err(Into::into);
        }
        let authority = self.reserve_task_admission(ctx.task_id,
            format!("attempt/{attempt_id}/dispatch"), operation_id, attempt_id,
            &serde_json::json!({"kind": "native.dispatch", "invocation": ctx,
                "operation": operation, "attempt": attempt}))?;
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                self.check_dispatch_owner(&tx)?;
                let mut task = match read_task(&tx, ctx.task_id)? {
                    Some(task) => task,
                    None => return Ok(NativeDispatchTransition::Fenced),
                };
                let operation: OperationRecord = read_json(
                    &tx, "SELECT data FROM operations WHERE operation_id=?1", operation_id,
                )?.context("dispatch operation missing")?;
                let attempt: AttemptRecord = read_json(
                    &tx, "SELECT data FROM attempts WHERE attempt_id=?1", attempt_id,
                )?.context("dispatch attempt missing")?;
                ensure!(operation.operation_id == operation_id && operation.task_id == ctx.task_id
                    && attempt.attempt_id == attempt_id && attempt.operation_id == operation_id
                    && attempt.invocation_id == ctx.invocation_id && attempt.epoch == ctx.epoch,
                    "dispatch operation/attempt belongs to another invocation");
                if has_native_dispatch(&task, ctx, operation_id, attempt_id)? {
                    return Ok(NativeDispatchTransition::AlreadyCommitted);
                }
                authority.check(&tx, self.capabilities.incarnation, Some(task.agent_id))?;
                if !self.native_invocation_current_tx(&tx, &task, ctx)? {
                    return Ok(NativeDispatchTransition::Fenced);
                }
                ensure!(operation.state == OperationState::InFlight
                    && attempt.dispatch_stage == AttemptDispatchStage::Armed
                    && attempt.final_receipt_id.is_none(),
                    "native dispatch attempt is not armed");
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                insert_native_dispatch_marker(&mut task, ctx, operation_id, attempt_id, commit)?;
                task.record_revision = task.record_revision.next();
                task.updated_commit = commit;
                write_task(&tx, &task)?;
                child_log(&tx, self, commit, 1)?;
                let replayed = authority.record_admission(&tx, commit)?;
                tx.commit()?;
                authority.materialized();
                Ok(if replayed { NativeDispatchTransition::AlreadyCommitted }
                    else { NativeDispatchTransition::Won })
            },
            storage_failure,
        )
    }

    pub(crate) fn native_invocation_current_tx(
        &self, tx: &Transaction<'_>, task: &TaskRecord, ctx: &TaskInvocation,
    ) -> Result<bool> {
        self.check_dispatch_owner(tx)?;
        let head = read_head(tx, task.agent_id)?;
        if task.abort_request.is_some() || task.task_revision != ctx.task_revision
            || head.controller_epoch != ctx.epoch
            || head.software_generation != ctx.software_generation
            || !matches!(head.mode, SubjectMode::Active | SubjectMode::Paused)
            || !matches!(task.state, TaskState::Running { invocation_id, epoch, mode: RunMode::Run, .. }
                if invocation_id == ctx.invocation_id && epoch == ctx.epoch)
        {
            return Ok(false);
        }
        ensure_owner_active(tx, task, &head)?;
        Ok(true)
    }

    /// 截止时只结束本地等待。原操作留在 Reconciling，迟到的 E1 仍可独立对账。
    /// 已有证据优先。仅在原 attempt 从未收到回执时补记失联事实。
    pub fn interrupt_native_wait(&self, task: &TaskRecord, operation: &OperationRecord, reason: &str) -> Result<bool> {
        use shenko_types::evidence::DecodeStatus;
        let id = task.task_id;
        let op = operation.operation_id;
        if !memo_flag(task, NATIVE_CHILD) || task.abort_request.is_some()
            || !matches!(task.state, TaskState::Running { .. } | TaskState::Pending { .. })
            || memo_uuid(task, NATIVE_OPERATION_ID) != Some(op) || operation.task_id != id
            || operation.state == OperationState::Resolved || operation.effect_status != EffectStatus::Unknown
            || task.memos.contains_key(COGNITION_IMPORTED) { return Ok(false); }
        {
            let conn = self.ledger.conn.lock();
            let Some(stored) = read_task(&conn, id)? else { return Ok(false); };
            let head = read_head(&conn, stored.agent_id)?;
            if stored.record_revision != task.record_revision || stored.state != task.state
                || stored.agent_id != task.agent_id || stored.abort_request.is_some()
                || !memo_flag(&stored, NATIVE_CHILD) || stored.memos.contains_key(COGNITION_IMPORTED)
                || memo_uuid(&stored, NATIVE_OPERATION_ID) != Some(op)
                || !task_owner_active(&conn, &stored, &head)? || unfinished_children(&conn, id)? {
                return Ok(false);
            }
        }
        let attempt = self.external_operation_attempt(op)?;
        let detail = interrupted_wait_detail(reason, op, attempt.attempt_id);
        let local_id = wait_receipt_id(attempt.attempt_id);
        let receipt_id = if let Some(receipt) = attempt.final_receipt_id {
            receipt
        } else if operation.state == OperationState::Reconciling
            && self.external_attempt_first_evidence(op, attempt.attempt_id)?
                .is_some_and(|receipt| local_wait_receipt(&receipt))
        {
            // E1 提交后、冻结前退出，重用原观察，不重新生成时间或来源。
            local_id
        } else {
            let raw = self.cas.seal_object(&serde_json::to_vec(&detail)?, "application/json",
                "native-child", "native-wait-interrupted", 1)?.object;
            let receipt_id = local_id;
            let receipt = EvidenceReceipt {
                record_schema_version: 1, receipt_id, operation_id: Some(op), attempt_id: Some(attempt.attempt_id),
                source_id: "native.wait.interrupted".into(), source_instance_id: self.capabilities.incarnation.to_string(),
                source_event_key: Some(format!("native-wait/{}", attempt.attempt_id)), producer_epoch: None,
                producer_schema_version: Some("1".into()), raw_ref: raw.clone(), normalized_ref: Some(raw),
                decoder_ref: None, decode_status: DecodeStatus::Decoded, observation_level: None,
                observed_at: Some(chrono::Utc::now()), received_commit: operation.prepared_commit,
            };
            let guard = crate::external::ExternalEvidenceFold { expected_revision: operation.record_revision,
                terminal_content_conflict: false, source_operation: None, source_reads: &[], receipt_scopes: &[] };
            if self.record_external_evidence_if_current(op, attempt.attempt_id, receipt, None,
                EffectStatus::Unknown, guard)?.is_none() { return Ok(false); }
            receipt_id
        };
        let evidence = self.external_evidence(receipt_id)?;
        validate_evidence(self, op, attempt.attempt_id, &evidence)?;
        let expected_final = attempt.final_receipt_id;
        let interruption = CompletionMemo { operation_id: op, receipt_id, invocation_id: attempt.invocation_id,
            outcome: TaskOutcome::Interrupted, result: Some(detail), evidence_ref: evidence.raw_ref };
        if self.has_commit_authority() {
            let phase = crate::native_transition::NativeT2Phase::InterruptWait {
                expected_revision: task.record_revision,
                reason: reason.to_owned(),
            };
            return Ok(self.canonical_native_completion(id, phase, interruption)?.is_some());
        }
        let authority = self.reserve_authority()?;
        // 读取与保留之间若已安装提交授权，下一轮必须走冻结准入。
        if self.has_commit_authority() { return Ok(false); }
        authority.with_mutation(&self.ledger, || {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            authority.check(&tx, self.capabilities.incarnation, Some(task.agent_id))?;
            self.check_dispatch_owner(&tx)?;
            let Some(current) = read_task(&tx, id)? else { return Ok(false); };
            let head = read_head(&tx, current.agent_id)?;
            if current.record_revision != task.record_revision || current.task_revision != task.task_revision
                || current.state != task.state || current.abort_request.is_some()
                || memo_uuid(&current, NATIVE_OPERATION_ID) != Some(op)
                || !matches!(head.mode, SubjectMode::Active | SubjectMode::Paused)
                || !task_owner_active(&tx, &current, &head)? || unfinished_children(&tx, id)? {
                return Ok(false);
            }
            let latest: OperationRecord = read_json(&tx, "SELECT data FROM operations WHERE operation_id=?1", op)?
                .context("operation_missing")?;
            let original: AttemptRecord = read_json(&tx, "SELECT data FROM attempts WHERE attempt_id=?1", attempt.attempt_id)?
                .context("attempt_missing")?;
            if latest.task_id != id || latest.state != OperationState::Reconciling
                || latest.effect_status != EffectStatus::Unknown || original.operation_id != op
                || original.final_receipt_id != expected_final { return Ok(false); }
            finalize_task(&tx, self, current, interruption)?;
            tx.commit()?;
            authority.materialized();
            Ok(true)
        }, storage_failure)
    }

    /// T2 binds an actually resolved operation and its sealed E1 to a durable
    /// result entry and subject-ready inbox projection in one SQL transaction.
    pub fn complete_native_task(
        &self,
        claim: &NativeTaskClaim,
        operation: &OperationRecord,
    ) -> Result<Option<TaskResult>> {
        {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction()?;
            let Some(task) = read_task(&tx, claim.task.task_id)? else { return Ok(None); };
            if task.is_terminal() { return read_result_for_task(&tx, task.task_id); }
            if !self.native_invocation_current_tx(&tx, &task, &claim.invocation)? { return Ok(None); }
        }
        let completion = self.validate_completion(claim.operation_id, operation)?;
        if self.has_commit_authority() {
            return self.canonical_native_completion(claim.task.task_id,
                crate::native_transition::NativeT2Phase::Complete { invocation: claim.invocation.clone() },
                completion).map_err(Into::into);
        }
        let authority = self.reserve_task_control(claim.task.task_id, "complete", &serde_json::json!({
            "kind":"native.complete", "task_id":claim.task.task_id,
            "invocation":claim.invocation, "completion":completion,
        }))?;
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                authority.check(&tx, self.capabilities.incarnation, None)?;
                self.check_dispatch_owner(&tx)?;
                let Some(mut task) = read_task(&tx, claim.task.task_id)? else {
                    return Ok(None);
                };
                if task.is_terminal() {
                    return read_result_for_task(&tx, task.task_id);
                }
                if task.abort_request.is_some()
                    || task.task_revision != claim.invocation.task_revision
                    || !matches!(task.state, TaskState::Running { invocation_id, epoch, .. }
                        if invocation_id == claim.invocation.invocation_id
                            && epoch == claim.invocation.epoch)
                {
                    return Ok(None);
                }
                if !self.native_invocation_current_tx(&tx, &task, &claim.invocation)? {
                    return Ok(None);
                }
                ensure_current_operation(&tx, &completion)?;
                if unfinished_children(&tx, task.task_id)? {
                    task.state = TaskState::Completing {
                        outcome_ref: completion.evidence_ref.clone(),
                    };
                    task.record_revision = task.record_revision.next();
                    task.memos
                        .insert(NATIVE_COMPLETION.into(), serde_json::to_value(&completion)?);
                    let seq = self.ledger.allocate_seq(&tx)?;
                    let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                    task.updated_commit = commit;
                    write_task(&tx, &task)?;
                    authority.record_admission(&tx, commit)?;
                    child_log(&tx, self, commit, 1)?;
                    tx.commit()?;
                    authority.materialized();
                    return Ok(None);
                }
                let result = finalize_task(&tx, self, task, completion)?;
                authority.record_admission(&tx, result.commit_ref)?;
                tx.commit()?;
                authority.materialized();
                Ok(Some(result))
            },
            storage_failure,
        )
    }

    /// Completing is reopened from its memo, not from an in-memory callback.
    pub fn finish_native_completing(&self, task_id: EntityId) -> Result<Option<TaskResult>> {
        {
            let conn = self.ledger.conn.lock();
            let Some(task) = read_task(&conn, task_id)? else { return Ok(None); };
            if task.is_terminal() { return read_result_for_task(&conn, task_id); }
            let head = read_head(&conn, task.agent_id)?;
            if !matches!(task.state, TaskState::Completing { .. }) || unfinished_children(&conn, task_id)?
                || !task_owner_active(&conn, &task, &head)? { return Ok(None); }
        }
        if self.has_commit_authority() {
            let task = self.external_task(task_id)?;
            let completion: CompletionMemo = serde_json::from_value(task.memos.get(NATIVE_COMPLETION)
                .cloned().context("missing native completion memo")?)?;
            return self.canonical_native_completion(task_id, crate::native_transition::NativeT2Phase::Finish,
                completion).map_err(Into::into);
        }
        let authority = self.reserve_task_control(task_id, "finish", &serde_json::json!({
            "kind":"native.finish", "task_id":task_id,
        }))?;
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                authority.check(&tx, self.capabilities.incarnation, None)?;
                self.check_dispatch_owner(&tx)?;
                let Some(task) = read_task(&tx, task_id)? else {
                    return Ok(None);
                };
                if task.is_terminal() {
                    return read_result_for_task(&tx, task.task_id);
                }
                if !matches!(task.state, TaskState::Completing { .. })
                    || unfinished_children(&tx, task_id)?
                {
                    return Ok(None);
                }
                let completion: CompletionMemo = serde_json::from_value(
                    task.memos
                        .get(NATIVE_COMPLETION)
                        .cloned()
                        .context("missing native completion memo")?,
                )?;
                ensure_current_operation(&tx, &completion)?;
                let result = finalize_task(&tx, self, task, completion)?;
                authority.record_admission(&tx, result.commit_ref)?;
                tx.commit()?;
                authority.materialized();
                Ok(Some(result))
            },
            storage_failure,
        )
    }

    fn validate_completion(
        &self,
        expected_operation: EntityId,
        operation: &OperationRecord,
    ) -> Result<CompletionMemo> {
        ensure!(
            operation.operation_id == expected_operation
                && operation.state == OperationState::Resolved
                && operation.outcome.is_some()
                && !operation.outcome_conflict
                && operation.effect_status != EffectStatus::Unknown,
            "operation_not_conclusively_resolved"
        );
        let attempt = self.external_operation_attempt(operation.operation_id)?;
        ensure!(
            attempt.operation_id == operation.operation_id
                && attempt.dispatch_stage == AttemptDispatchStage::Ended,
            "attempt_not_ended"
        );
        let receipt_id = attempt.final_receipt_id.context("missing final receipt")?;
        let evidence = self.external_evidence(receipt_id)?;
        validate_evidence(self, operation.operation_id, attempt.attempt_id, &evidence)?;
        let result = evidence
            .normalized_ref
            .as_ref()
            .map(|object| read_normalized_result(self, object))
            .transpose()?;
        let outcome = match operation.outcome.unwrap() {
            OperationOutcome::Succeeded => TaskOutcome::Succeeded,
            OperationOutcome::Failed => TaskOutcome::Failed {
                reason: "native operation failed; inspect sealed evidence".into(),
            },
            OperationOutcome::Cancelled => TaskOutcome::Cancelled,
            OperationOutcome::Interrupted => TaskOutcome::Interrupted,
        };
        Ok(CompletionMemo {
            operation_id: operation.operation_id,
            receipt_id,
            invocation_id: attempt.invocation_id,
            outcome,
            result,
            evidence_ref: evidence.raw_ref,
        })
    }

    pub fn native_task_result(&self, task_id: EntityId) -> Result<Option<TaskResult>> {
        let conn = self.ledger.conn.lock();
        read_result_for_task(&conn, task_id)
    }

    /// Durable ready projection, undecoded: S1 dispositions, not an in-memory
    /// broadcast or a single high-water cursor, decide whether a result still
    /// needs delivery.
    ///
    /// The row identity travels with the original bytes so a consumer that
    /// cannot decode one row can name it, leave the durable fact untouched and
    /// keep delivering the rest (X11).
    pub fn ready_native_result_rows(
        &self,
        agent_id: EntityId,
        limit: usize,
    ) -> Result<Vec<(EntityId, String)>> {
        Ok(self.ready_native_result_page(agent_id, None, limit)?.0)
    }

    /// One page of ready native results at or after `cursor`.
    ///
    /// A result is ready while its effective disposition on the head's lineage
    /// (the nearest branch that disposed it, as in the durable inbox drain) is
    /// absent or deferred. A terminal disposition is never reverted on that
    /// lineage, so every row before the oldest one without such a disposition
    /// stays settled: the returned cursor is that low-water mark (a deferral
    /// that is not delivered still holds it down), valid only for the same
    /// head branch, and a consumer polling four times a second reads from it
    /// instead of re-deciding every result this subject ever received.
    pub fn ready_native_result_page(
        &self,
        agent_id: EntityId,
        cursor: Option<&NativeResultCursor>,
        limit: usize,
    ) -> Result<NativeResultPage> {
        let conn = self.ledger.conn.lock();
        let Some(branch_id) = conn
            .query_row(
                "SELECT branch_id FROM subject_branch_heads WHERE agent_id=?1",
                [agent_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok((Vec::new(), None));
        };
        let floor = cursor
            .filter(|cursor| cursor.branch_id == branch_id)
            .map_or(0, |cursor| cursor.floor);
        let sql = ready_native_page_sql();
        let rows = conn
            .prepare_cached(&sql)?
            .query_map(params![agent_id.to_string(), branch_id, floor, limit as i64], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // Only a terminal disposition is never reverted on this lineage, so
        // the floor is the oldest result without one; past the newest result
        // when there is none. The same connection lock admits no result
        // between these reads.
        let unsettled = conn
            .prepare_cached(&native_unsettled_floor_sql())?
            .query_row(params![agent_id.to_string(), branch_id, floor, 1], |row| row.get::<_, i64>(0))
            .optional()?;
        let floor = match unsettled {
            Some(rowid) => rowid,
            None => conn.query_row(
                "SELECT COALESCE(MAX(rowid),-1)+1 FROM inbox_events
                 WHERE agent_id=?1 AND kind='task_result' AND source='native-child'",
                [agent_id.to_string()],
                |row| row.get::<_, i64>(0),
            )?.max(floor),
        };
        let rows = rows
            .into_iter()
            .map(|(_, event_id, data)| {
                let event_id = event_id
                    .parse::<EntityId>()
                    .map_err(|error| anyhow::anyhow!("result event identity is not an id: {error}"))?;
                Ok((event_id, data))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((rows, Some(NativeResultCursor { branch_id, floor })))
    }

    /// Durable ready results, decoded strictly.
    pub fn ready_native_results(
        &self,
        agent_id: EntityId,
        limit: usize,
    ) -> Result<Vec<TaskResult>> {
        self.ready_native_result_rows(agent_id, limit)?
            .into_iter()
            .map(|(event_id, data)| {
                let result: TaskResult = serde_json::from_str(&data)?;
                ensure!(
                    result.result_id == event_id,
                    "result_event_identity_mismatch"
                );
                Ok(result)
            })
            .collect()
    }
}

fn validate_evidence(
    store: &Store,
    operation_id: EntityId,
    attempt_id: EntityId,
    evidence: &EvidenceReceipt,
) -> Result<()> {
    ensure!(
        evidence.operation_id == Some(operation_id) && evidence.attempt_id == Some(attempt_id),
        "receipt_identity_mismatch"
    );
    let bytes = store.cas.read_object(&evidence.raw_ref.digest)?;
    ensure!(
        bytes.len() as u64 == evidence.raw_ref.bytes
            && Digest::blake3(&bytes) == evidence.raw_ref.digest,
        "result_evidence_closure_incomplete"
    );
    Ok(())
}

fn read_normalized_result(store: &Store, object: &ObjectRef) -> Result<serde_json::Value> {
    const MAX_NORMALIZED_RESULT_BYTES: u64 = 512 * 1024;
    ensure!(
        object.bytes <= MAX_NORMALIZED_RESULT_BYTES,
        "normalized_result_too_large"
    );
    let bytes = store.cas.read_object(&object.digest)?;
    ensure!(
        bytes.len() as u64 == object.bytes && Digest::blake3(&bytes) == object.digest,
        "normalized_result_closure_incomplete"
    );
    Ok(serde_json::from_slice(&bytes)?)
}

fn ensure_current_operation(tx: &Transaction<'_>, completion: &CompletionMemo) -> Result<()> {
    let operation: OperationRecord = read_json(
        tx,
        "SELECT data FROM operations WHERE operation_id=?1",
        completion.operation_id,
    )?
    .context("operation_missing")?;
    ensure!(
        operation.state == OperationState::Resolved
            && operation.outcome.is_some()
            && !operation.outcome_conflict
            && operation.effect_status != EffectStatus::Unknown,
        "operation_changed_before_t2"
    );
    let attempt: AttemptRecord = read_json(
        tx,
        "SELECT data FROM attempts WHERE attempt_id=(
           SELECT attempt_id FROM attempts WHERE operation_id=?1 ORDER BY rowid LIMIT 1)",
        completion.operation_id,
    )?
    .context("attempt_missing")?;
    ensure!(
        attempt.dispatch_stage == AttemptDispatchStage::Ended
            && attempt.final_receipt_id == Some(completion.receipt_id)
            && attempt.invocation_id == completion.invocation_id,
        "attempt_receipt_changed_before_t2"
    );
    Ok(())
}

fn finalize_task(
    tx: &Transaction<'_>,
    store: &Store,
    mut task: TaskRecord,
    completion: CompletionMemo,
) -> Result<TaskResult> {
    let result_id = memo_uuid(&task, NATIVE_RESULT_ID).context("missing stable result id")?;
    let seq = store.ledger.allocate_seq(tx)?;
    let commit = CommitRef::new(store.ledger.ledger_id(), seq);
    task.state = TaskState::Terminal {
        outcome_ref: completion.evidence_ref.clone(),
    };
    task.record_revision = task.record_revision.next();
    task.updated_commit = commit;
    task.terminal_at = Some(chrono::Utc::now());
    task.memos.remove(NATIVE_RECOVERY);
    task.memos.remove(NATIVE_SETTLEMENT_ONLY);
    task.memos.remove(NATIVE_PARK);
    task.memos.remove("native_diagnostic");
    let result = TaskResult {
        schema_version: 1,
        result_id,
        task_id: task.task_id,
        task_revision: task.task_revision,
        task_record_revision: task.record_revision,
        invocation_id: completion.invocation_id,
        operation_id: completion.operation_id,
        receipt_id: completion.receipt_id,
        outcome: completion.outcome,
        result: completion.result,
        evidence_ref: completion.evidence_ref,
        commit_ref: commit,
    };
    let data = serde_json::to_string(&result)?;
    write_task(tx, &task)?;
    tx.execute(
        "INSERT INTO task_results(result_id,task_id,agent_id,kind,data,commit_seq)
         VALUES(?1,?2,?3,'native_child',?4,?5)",
        params![
            result_id.to_string(),
            task.task_id.to_string(),
            task.agent_id.to_string(),
            data,
            commit.seq.0 as i64
        ],
    )?;
    tx.execute(
        "INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data)
         VALUES(?1,?2,'task_result','native-child',0,?3)",
        params![result_id.to_string(), task.agent_id.to_string(), data],
    )?;
    child_log(tx, store, commit, 3)?;
    Ok(result)
}

/// A fork never transfers pending execution merely because the agent ID is
/// unchanged. New calls need the current authoring branch or an explicit local
/// admission into that branch; original E1 does not use this check.
pub(crate) fn task_in_current_branch(
    conn: &rusqlite::Connection, task: &TaskRecord, head: &SubjectBranchHead,
) -> Result<bool> {
    let mut current = task.clone();
    let mut bound = false;
    let mut seen = HashSet::new();
    for _ in 0..64 {
        ensure!(current.agent_id == head.agent_id, "task owner subject mismatch");
        if current.kind == "subject_root" {
            return Ok(current.task_id == head.subject_root_task_id);
        }
        if let Some(step_id) = current.created_by_step_id {
            let raw: String = conn.query_row("SELECT data FROM subject_steps WHERE step_id=?1",
                [step_id.to_string()], |row| row.get(0))?;
            let step: shenko_types::subject::SubjectStep = serde_json::from_str(&raw)?;
            if step.branch_id != head.branch_id { return Ok(false); }
            bound = true;
        }
        if let Some(branch) = current.memos.get("subject_branch_id") {
            let branch: EntityId = serde_json::from_value(branch.clone())?;
            if branch.0 != head.branch_id.0 { return Ok(false); }
            bound = true;
        }
        match current.owner {
            TaskOwner::Conversation { id } => {
                ensure!(id == task.conversation_id, "conversation_owner_mismatch");
                return Ok(bound || head.branch_origin.is_none());
            }
            TaskOwner::Task { id } => {
                if id == head.subject_root_task_id { return Ok(true); }
                ensure!(seen.insert(id), "task_owner_cycle");
                current = read_task(conn, id)?.context("task_owner_missing")?;
            }
        }
    }
    anyhow::bail!("task_owner_depth_exceeded")
}

fn task_owner_active(
    conn: &rusqlite::Connection, task: &TaskRecord, head: &SubjectBranchHead,
) -> Result<bool> {
    if !task_in_current_branch(conn, task, head)? { return Ok(false); }
    let mut owner = task.owner.clone();
    let mut seen = HashSet::new();
    for _ in 0..64 {
        match owner {
            TaskOwner::Conversation { .. } => return Ok(true),
            TaskOwner::Task { id } => {
                if id == head.subject_root_task_id { return Ok(true); }
                ensure!(seen.insert(id), "task_owner_cycle");
                let parent = read_task(conn, id)?.context("task_owner_missing")?;
                if parent.abort_request.is_some() || parent.is_terminal() { return Ok(false); }
                owner = parent.owner;
            }
        }
    }
    anyhow::bail!("task_owner_depth_exceeded")
}

pub(crate) fn ensure_owner_active(
    tx: &Transaction<'_>, task: &TaskRecord, head: &SubjectBranchHead,
) -> Result<()> {
    ensure!(task_owner_active(tx, task, head)?, "task branch or owner is inactive");
    Ok(())
}

fn collect_cancel_scope(
    conn: &rusqlite::Connection,
    target: TaskRecord,
    scope: AbortScope,
) -> Result<Vec<TaskRecord>> {
    let target_id = target.task_id;
    let mut visited = HashSet::from([target_id]);
    let mut out = vec![target];
    if scope == AbortScope::Task {
        return Ok(out);
    }
    let mut frontier = vec![(target_id, 0usize)];
    let mut stmt = conn.prepare_cached(crate::native_facts::CHILDREN_BY_OWNER_SQL)?;
    while let Some((parent_id, depth)) = frontier.pop() {
        if depth >= 64 {
            continue;
        }
        let rows = stmt
            .query_map([parent_id.to_string()], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for raw in rows {
            let child: TaskRecord = serde_json::from_str(&raw)?;
            if scope == AbortScope::SubtreeOrdinary && child.background {
                continue;
            }
            if visited.insert(child.task_id) {
                frontier.push((child.task_id, depth + 1));
                out.push(child);
            }
        }
    }
    Ok(out)
}

pub(crate) fn native_claim_ids(task: &TaskRecord) -> (EntityId, EntityId, EntityId) {
    let stable = task.task_id.to_string();
    (memo_uuid(task, NATIVE_OPERATION_ID).unwrap_or_else(|| EntityId::derived("native-operation-v1", stable.as_bytes())),
     memo_uuid(task, NATIVE_RESULT_ID).unwrap_or_else(|| EntityId::derived("native-result-v1", stable.as_bytes())),
     EntityId::derived("native-invocation-v1", format!("{}:{}", task.task_id, task.record_revision.0).as_bytes()))
}

fn pending_checkpoint(state: &TaskState) -> Option<ObjectRef> {
    match state {
        TaskState::Pending { checkpoint_ref }
        | TaskState::Running { checkpoint_ref, .. }
        | TaskState::Waiting { checkpoint_ref, .. } => checkpoint_ref.clone(),
        _ => None,
    }
}

pub(crate) fn park_position(task_id: EntityId, revision: RecordRevision) -> String {
    format!("task/{task_id}/park/{}", revision.0)
}

fn park_preparation_changed(error: &ShenkoError, subject: EntityId, task: EntityId) -> bool {
    use shenko_types::error::ControlPreparationRecord;
    match error {
        ShenkoError::ControlPreparationChanged { subject_id, record, record_id, .. } if *subject_id == subject => {
            match record {
                ControlPreparationRecord::SubjectHead => true,
                ControlPreparationRecord::Task => *record_id != task,
                ControlPreparationRecord::Step => false,
            }
        }
        // reserve_admission 仅将 prepare 明确拒绝的计划转成此冲突。
        // 不接收 acquire 返回的原始协议错误或获选后的围栏。
        ShenkoError::Conflict(_) => crate::authority::is_superseded_plan(error),
        _ => false,
    }
}

/// Whether another park would only repeat the current one. A reconciling park
/// whose wait has elapsed was queried again without an answer, so it is due a
/// new, longer wait.
fn already_parked(task: &TaskRecord, reason: &str, retryable: bool) -> bool {
    park_reason(task) == Some(reason)
        && matches!(task.state, TaskState::Pending { .. })
        && matches!(&task.dispatch_eligibility, DispatchEligibility::Parked { until_utc, .. }
            if !(retryable && reason == RECONCILING
                && until_utc.is_some_and(|until| until <= chrono::Utc::now())))
}

/// Twice the previous wait of this unresolved operation, up to the ceiling.
/// A new claim removes the memo, so a fresh invocation starts at one second.
fn next_reconcile_delay(task: &TaskRecord) -> i64 {
    let previous = task.memos.get("native_diagnostic")
        .and_then(|memo| memo["retry_after_secs"].as_i64())
        .unwrap_or(1);
    previous.saturating_mul(2).clamp(1, MAX_RECONCILE_DELAY_SECS)
}

fn parked(
    task_id: EntityId,
    _reason: &str,
    until: Option<chrono::DateTime<chrono::Utc>>,
) -> DispatchEligibility {
    // The task's own native_diagnostic memo holds bounded reason detail. This
    // stable reference is never a hash of a natural-language goal or outcome.
    DispatchEligibility::Parked {
        reason_ref: task_id,
        until_utc: until,
    }
}

const GENERATION_YIELD_TASKS_SQL: &str = "SELECT data FROM tasks
    WHERE json_extract(data,'$.agent_id')=?1
      AND json_extract(data,'$.memos.native_generation_yield') IS NOT NULL
    ORDER BY updated_commit_seq DESC, task_id DESC LIMIT ?2";

const QUEUED_MODEL_CHILD_FIRST_SQL: &str = "SELECT data, created_at FROM tasks
         WHERE json_extract(data,'$.kind')='model.child'
           AND json_extract(data,'$.memos.cognition_imported') IS NULL
           AND json_extract(data,'$.state.status') IN ('pending','running')
           AND json_extract(data,'$.memos.native_generation_yield') IS NULL
         ORDER BY created_at,task_id LIMIT ?1";

const QUEUED_MODEL_CHILD_AFTER_SQL: &str = "SELECT data, created_at FROM tasks
         WHERE json_extract(data,'$.kind')='model.child'
           AND json_extract(data,'$.memos.cognition_imported') IS NULL
           AND json_extract(data,'$.state.status') IN ('pending','running')
           AND json_extract(data,'$.memos.native_generation_yield') IS NULL
           AND (created_at, task_id) > (?1, ?2)
         ORDER BY created_at,task_id LIMIT ?3";

fn is_yield_conflict(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ShenkoError>().is_some_and(|e| matches!(e, ShenkoError::Conflict(_)))
}

fn yield_eligible_tx(
    conn: &rusqlite::Connection,
    task: &TaskRecord,
    head: &SubjectBranchHead,
) -> Result<bool> {
    Ok(!task.is_terminal()
        && matches!(task.state, TaskState::Pending { .. } | TaskState::Running { .. })
        && task.abort_request.is_none()
        && matches!(task.dispatch_eligibility, DispatchEligibility::Ready)
        && !task.memos.contains_key(NATIVE_GENERATION_YIELD)
        && task_in_current_branch(conn, task, head)?
        && task_owner_active(conn, task, head)?)
}


/// One bounded page of active model.child task IDs plus its next keyset cursor.
pub type ActiveModelChildPage = (Vec<EntityId>, Option<(String, EntityId)>);

fn read_active_model_children_tx(
    conn: &rusqlite::Connection,
    after: Option<(&str, EntityId)>,
    limit: usize,
) -> Result<ActiveModelChildPage> {
    debug_assert_eq!(crate::external::MODEL_CHILD_KIND, "model.child");
    let fetch = limit.min(256);
    let rows = match after {
        None => {
            let mut query = conn.prepare_cached(QUEUED_MODEL_CHILD_FIRST_SQL)?;
            query
                .query_map(rusqlite::params![fetch as i64], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        Some((created_after, id_after)) => {
            let mut query = conn.prepare_cached(QUEUED_MODEL_CHILD_AFTER_SQL)?;
            query
                .query_map(
                    rusqlite::params![created_after, id_after.to_string(), fetch as i64],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
    };
    let count = rows.len();
    let mut last_cursor = None;
    let mut ids = Vec::new();
    for (data, created) in rows {
        let task: TaskRecord = serde_json::from_str(&data)?;
        last_cursor = Some((created, task.task_id));
        let head = read_head(conn, task.agent_id)?;
        if yield_eligible_tx(conn, &task, &head)? {
            ids.push(task.task_id);
        }
    }
    let next_cursor = if count == fetch { last_cursor } else { None };
    Ok((ids, next_cursor))
}

const CANDIDATE_PAGE_SQL: &str = "SELECT data, created_at FROM tasks
         WHERE json_extract(data,'$.kind') NOT IN ('subject_publication','subject_root')
           AND json_extract(data,'$.memos.cognition_imported') IS NULL
           AND json_extract(data,'$.state.status') IN ('pending','running','completing')
           AND (?1='' OR created_at>?1 OR (created_at=?1 AND task_id>?2))
         ORDER BY created_at,task_id LIMIT ?3";

const SCAN_UPPER_SQL: &str = "SELECT data,created_at FROM tasks
             WHERE json_extract(data,'$.kind') NOT IN ('subject_publication','subject_root')
               AND json_extract(data,'$.memos.cognition_imported') IS NULL
               AND json_extract(data,'$.state.status') IN ('pending','running','completing')
               AND (?1='' OR created_at<?1 OR (created_at=?1 AND task_id<?2))
             ORDER BY created_at DESC, task_id DESC LIMIT 256";

fn read_candidate_page(
    conn: &rusqlite::Connection,
    after: Option<(&str, EntityId)>,
    limit: usize,
) -> Result<Vec<(String, TaskRecord)>> {
    let (created_after, id_after) = after
        .map(|(created, id)| (created.to_string(), id.to_string()))
        .unwrap_or_default();
    let mut query = conn.prepare_cached(CANDIDATE_PAGE_SQL)?;
    let rows = query
        .query_map(rusqlite::params![created_after, id_after, limit as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(data, created)| {
            Ok((created, serde_json::from_str(&data)?))
        })
        .collect()
}

fn read_candidates_tx(
    conn: &rusqlite::Connection, after: Option<(&str, EntityId)>, limit: usize,
) -> Result<Vec<(String, TaskRecord)>> {
    if limit == 0 { return Ok(Vec::new()); }
    let mut cursor = after.map(|(created, id)| (created.to_owned(), id));
    let mut candidates = Vec::new();
    let page_size = limit.min(256);
    loop {
        let page = read_candidate_page(conn, cursor.as_ref().map(|(created, id)| (created.as_str(), *id)), page_size)?;
        let count = page.len();
        for (created, task) in page {
            cursor = Some((created.clone(), task.task_id));
            let head = read_head(conn, task.agent_id)?;
            if task_in_current_branch(conn, &task, &head)? { candidates.push((created, task)); }
            if candidates.len() == limit { return Ok(candidates); }
        }
        if count < page_size { return Ok(candidates); }
    }
}

fn read_scan_upper_tx(conn: &rusqlite::Connection) -> Result<Option<(String, EntityId)>> {
    let mut before = (String::new(), String::new());
    loop {
        let mut query = conn.prepare_cached(SCAN_UPPER_SQL)?;
        let rows = query.query_map(params![before.0, before.1],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let count = rows.len();
        for (data, created) in rows {
            let task: TaskRecord = serde_json::from_str(&data)?;
            let head = read_head(conn, task.agent_id)?;
            if task_in_current_branch(conn, &task, &head)? { return Ok(Some((created, task.task_id))); }
            before = (created, task.task_id.to_string());
        }
        if count < 256 { return Ok(None); }
    }
}

fn read_recovery_candidates_tx(conn: &rusqlite::Connection, after: &str) -> Result<Vec<(String, TaskRecord)>> {
    // Recovery is a complete startup pass, not one dispatch page. Unrelated
    // pending work must not hide a crashed running task, nor may page 257 wait
    // for another startup that will never happen in this runtime.
    let mut query = conn.prepare(
        "SELECT task_id,data FROM tasks
         WHERE task_id>?1 AND json_extract(data,'$.kind')!='subject_publication'
           AND json_extract(data,'$.memos.cognition_imported') IS NULL
           AND json_extract(data,'$.state.status')='running'
           AND (json_extract(data,'$.memos.native_child')=1
                OR json_extract(data,'$.kind')='delegation')
         ORDER BY task_id LIMIT 256",
    )?;
    let rows = query.query_map([after], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
    rows.map(|row| {
        let (key, data) = row?;
        Ok((key, serde_json::from_str(&data)?))
    }).collect()
}

/// Whether an operation of this task has not ended yet.
pub(crate) fn task_has_open_operation(conn: &rusqlite::Connection, id: EntityId) -> Result<bool> {
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM operations WHERE json_extract(data,'$.task_id')=?1
                       AND json_extract(data,'$.state') IS NOT 'resolved')",
        [id.to_string()], |row| row.get(0))?)
}

/// One subject's unfinished delegated tasks outside its current branch which
/// have no open operation, with that subject's head. `held` names decision
/// positions which belong to an unreconciled action.
fn abandoned_tasks(conn: &rusqlite::Connection, held: &HashSet<String>, limit: usize)
    -> Result<(Option<SubjectBranchHead>, Vec<TaskRecord>)>
{
    let mut query = conn.prepare(
        "SELECT data FROM tasks
         WHERE json_extract(data,'$.kind') NOT IN ('subject_publication','subject_root')
           AND json_extract(data,'$.memos.cognition_imported') IS NULL
           AND json_extract(data,'$.abort_request') IS NULL
           AND (json_extract(data,'$.state.status')='pending'
                OR (json_extract(data,'$.state.status')='running'
                    AND json_extract(data,'$.memos.native_child')=1))
         ORDER BY task_id",
    )?;
    let mut rows = query.query([])?;
    let mut subject: Option<SubjectBranchHead> = None;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let task: TaskRecord = serde_json::from_str(&row.get::<_, String>(0)?)?;
        if subject.as_ref().is_some_and(|head| head.agent_id != task.agent_id)
            || held.contains(&crate::authority::task_revision_position(&task)) { continue; }
        let head = read_head(conn, task.agent_id)?;
        if task_in_current_branch(conn, &task, &head)? || task_has_open_operation(conn, task.task_id)? { continue; }
        subject = Some(head);
        found.push(task);
        if found.len() == limit { break; }
    }
    Ok((subject, found))
}

pub(crate) fn read_task(conn: &rusqlite::Connection, id: EntityId) -> Result<Option<TaskRecord>> {
    read_json(conn, "SELECT data FROM tasks WHERE task_id=?1", id)
}

pub(crate) fn read_head(conn: &rusqlite::Connection, agent: EntityId) -> Result<SubjectBranchHead> {
    read_json(
        conn,
        "SELECT data FROM subject_branch_heads WHERE agent_id=?1",
        agent,
    )?
    .context("subject_head_missing")
}

fn read_json<T: serde::de::DeserializeOwned>(
    conn: &rusqlite::Connection,
    sql: &str,
    id: EntityId,
) -> Result<Option<T>> {
    let data: Option<String> = conn
        .query_row(sql, [id.to_string()], |row| row.get(0))
        .optional()?;
    data.map(|data| serde_json::from_str(&data).map_err(Into::into))
        .transpose()
}

pub(crate) fn wait_receipt_id(attempt: EntityId) -> EntityId {
    EntityId::derived("native-wait-interruption-v1", attempt.to_string().as_bytes())
}

pub(crate) fn local_wait_receipt(receipt: &EvidenceReceipt) -> bool {
    receipt.source_id == "native.wait.interrupted"
        && receipt.attempt_id.is_some_and(|attempt| receipt.receipt_id == wait_receipt_id(attempt))
}

pub(crate) fn interrupted_wait_detail(reason: &str, operation: EntityId, attempt: EntityId) -> serde_json::Value {
    serde_json::json!({"status":"interrupted", "effect":"unknown", "reason":reason,
        "operation_id":operation, "attempt_id":attempt})
}

pub(crate) fn read_result_for_task(
    conn: &rusqlite::Connection,
    task_id: EntityId,
) -> Result<Option<TaskResult>> {
    read_json(
        conn,
        "SELECT data FROM task_results WHERE task_id=?1",
        task_id,
    )
}

pub(crate) fn write_task(tx: &Transaction<'_>, task: &TaskRecord) -> Result<()> {
    let changed = tx.execute(
        "UPDATE tasks SET record_revision=?2,data=?3,updated_commit_seq=?4
         WHERE task_id=?1 AND record_revision=?5",
        params![
            task.task_id.to_string(),
            task.record_revision.0 as i64,
            serde_json::to_string(task)?,
            task.updated_commit.seq.0 as i64,
            (task.record_revision.0 - 1) as i64
        ],
    )?;
    ensure!(changed == 1, "stale_task_record");
    Ok(())
}

fn operation_exists(conn: &rusqlite::Connection, id: EntityId) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM operations WHERE operation_id=?1",
            [id.to_string()],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

impl Store {
    /// Whether any operation or task belongs to this task.
    pub fn task_owns_work(&self, task_id: EntityId) -> Result<bool> {
        Ok(self.ledger.conn.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM operations WHERE json_extract(data,'$.task_id')=?1)
                 OR EXISTS(SELECT 1 FROM tasks WHERE json_extract(data,'$.owner.kind')='task'
                           AND json_extract(data,'$.owner.id')=?1)",
            [task_id.to_string()], |row| row.get(0))?)
    }
}

pub(crate) const UNFINISHED_CHILDREN_SQL: &str = "SELECT task_id,
                json_extract(data,'$.state.status')='pending'
                AND json_extract(data,'$.memos.native_park') IS 'handler_failed'
                AND NOT EXISTS(SELECT 1 FROM operations
                               WHERE json_extract(operations.data,'$.task_id')=tasks.task_id), data
         FROM tasks
         WHERE json_extract(data,'$.owner.kind')='task'
           AND json_extract(data,'$.owner.id')=?1
           AND json_extract(data,'$.background')=0
           AND json_extract(data,'$.state.status')!='terminal'";

/// Whether a task still waits for work it owns. A handler that failed before
/// it armed an operation is over: nothing was sent, and its park is never
/// claimed again. Work such a child owned itself still counts.
pub(crate) fn unfinished_children(conn: &rusqlite::Connection, task_id: EntityId) -> Result<bool> {
    let mut open = conn.prepare_cached(UNFINISHED_CHILDREN_SQL)?;
    let mut owners = vec![task_id.to_string()];
    while let Some(owner) = owners.pop() {
        let mut rows = open.query([owner])?;
        while let Some(row) = rows.next()? {
            if !row.get::<_, bool>(1)? {
                return Ok(true);
            }
            owners.push(row.get(0)?);
        }
    }
    Ok(false)
}

fn child_log(tx: &Transaction<'_>, store: &Store, commit: CommitRef, count: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO commit_log(ledger_id,seq,incarnation,entity_count) VALUES(?1,?2,?3,?4)",
        params![
            commit.ledger_id.to_string(),
            commit.seq.0 as i64,
            store.capabilities.incarnation.to_string(),
            count
        ],
    )?;
    Ok(())
}

/// Native results of one agent on one head lineage, from a rowid floor, whose
/// nearest disposition on that lineage satisfies `nearest` (or that have
/// none). Parameters: agent, head branch, floor rowid, limit.
fn native_results_from_floor_sql(columns: &str, nearest: &str) -> String {
    format!(
        "WITH RECURSIVE lineage(branch_id, depth) AS (
             SELECT ?2, 0
             UNION ALL
             SELECT f.parent_branch_id, l.depth + 1
             FROM subject_branch_forks f
             JOIN lineage l ON f.branch_id = l.branch_id
             WHERE l.depth < (SELECT COUNT(*) FROM subject_branch_forks)
         )
         SELECT {columns} FROM inbox_events i
         WHERE i.agent_id=?1 AND i.kind='task_result' AND i.source='native-child'
           AND i.rowid>=?3
           AND COALESCE((
               SELECT {nearest} FROM subject_event_dispositions d
               JOIN lineage l ON l.branch_id=d.branch_id
               WHERE d.event_id=i.event_id
               ORDER BY l.depth LIMIT 1
           ), 1)
         ORDER BY i.rowid LIMIT ?4"
    )
}

/// Results still to deliver: no disposition yet, or a subject's deferral.
fn ready_native_page_sql() -> String {
    native_results_from_floor_sql("i.rowid,i.event_id,i.data",
        &crate::input_disposition::pending_disposition_sql("d.disposition"))
}

/// The oldest result not terminally disposed. A deferral of any reason,
/// including the legacy system one that is not delivered, can still be
/// replaced by a later step, so it holds the floor down.
fn native_unsettled_floor_sql() -> String {
    native_results_from_floor_sql("i.rowid",
        &crate::input_disposition::deferred_disposition_sql("d.disposition"))
}

fn storage_failure(error: &anyhow::Error) -> bool {
    error.is::<rusqlite::Error>() || error.is::<serde_json::Error>()
}

pub(crate) fn has_native_dispatch(
    task: &TaskRecord, ctx: &TaskInvocation, operation_id: EntityId, attempt_id: EntityId,
) -> Result<bool> {
    let attempt_key = attempt_id.to_string();
    if let Some(marker) = task.memos.get(NATIVE_DISPATCH) {
        // Old commits do not identify the attempted send. They
        // remain unresolved, never a license to send a new attempt.
        if marker.get("schema_version").is_none() {
            return Ok(true);
        }
        ensure!(marker.get("schema_version").and_then(|v| v.as_u64()) == Some(2),
            "unsupported native dispatch marker");
        let attempts = marker.get("attempts").and_then(|v| v.as_object())
            .context("invalid native dispatch attempt ledger")?;
        if let Some(value) = attempts.get(&attempt_key) {
            let previous = DispatchCommit::deserialize(value)?;
            ensure!(previous.operation_id == operation_id
                && previous.invocation_id == ctx.invocation_id
                && previous.task_revision == ctx.task_revision,
                "native dispatch commit identity mismatch");
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod dispatch_index_tests {
    use rusqlite::{Connection, params};

    fn plan(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> Vec<String> {
        let mut explain = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        explain.query_map(args, |row| row.get::<_, String>(3)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap()
    }

    #[test]
    fn generation_yield_index_upgrades_history_and_keeps_terminal_ties_in_order() {
        let conn = Connection::open_in_memory().unwrap();
        crate::migrations::run_migrations(&conn).unwrap();
        conn.execute_batch("DROP INDEX tasks_generation_yield").unwrap();
        for (id, agent, marker) in [("a", "a", true), ("b", "a", true), ("c", "a", false), ("d", "b", true)] {
            let data = serde_json::json!({
                "task_id": id, "agent_id": agent, "state": {"status": "cancelled"},
                "memos": {"native_generation_yield": marker.then_some(1)},
            });
            conn.execute("INSERT INTO tasks(task_id,data,updated_commit_seq) VALUES(?1,?2,7)",
                params![id, data.to_string()]).unwrap();
        }
        let query = || conn.prepare(super::GENERATION_YIELD_TASKS_SQL).unwrap()
            .query_map(params!["a", 1], |row| row.get::<_, String>(0)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap();
        let before = query();
        assert_eq!(before.len(), 1);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&before[0]).unwrap()["task_id"], "b");
        crate::migrations::run_migrations(&conn).unwrap();
        assert_eq!(query(), before);
        let details = plan(&conn, super::GENERATION_YIELD_TASKS_SQL, params!["a", 1]);
        assert!(details.iter().any(|line| line.contains("tasks_generation_yield")), "{details:?}");
        assert!(!details.iter().any(|line| line.contains("TEMP B-TREE")), "{details:?}");
    }

    /// The per-tick dispatcher scans and the child lookup walk only their
    /// partial indexes, not the whole ever-growing `tasks` table. Only stable
    /// plan properties are pinned: the named index is used and no temporary
    /// sort is built.
    #[test]
    fn dispatcher_scans_and_child_lookup_use_their_partial_indexes() {
        let conn = Connection::open_in_memory().unwrap();
        crate::migrations::run_migrations(&conn).unwrap();
        for (sql, args) in [
            (super::CANDIDATE_PAGE_SQL, params!["", "", 32]),
            (super::SCAN_UPPER_SQL, params!["", ""]),
        ] {
            let plan = plan(&conn, sql, args);
            assert!(plan.iter().any(|detail| detail.contains("tasks_dispatchable")), "{plan:?}");
            assert!(!plan.iter().any(|detail| detail.contains("TEMP B-TREE")), "{plan:?}");
        }
        let first_plan = plan(&conn, super::QUEUED_MODEL_CHILD_FIRST_SQL, params![32]);
        assert!(
            first_plan.iter().any(|detail| detail.contains("tasks_active_model_child")),
            "{first_plan:?}"
        );
        assert!(!first_plan.iter().any(|detail| detail.contains("TEMP B-TREE")), "{first_plan:?}");
        let after_plan = plan(
            &conn,
            super::QUEUED_MODEL_CHILD_AFTER_SQL,
            params!["2026-01-01T00:00:00Z", "00000000-0000-0000-0000-000000000000", 32],
        );
        assert!(
            after_plan.iter().any(|detail| detail.contains("tasks_active_model_child")),
            "{after_plan:?}"
        );
        assert!(!after_plan.iter().any(|detail| detail.contains("TEMP B-TREE")), "{after_plan:?}");
        let child = plan(&conn, super::UNFINISHED_CHILDREN_SQL, params!["t"]);
        assert!(child.iter().any(|detail| detail.contains("tasks_owner_task")), "{child:?}");
        // The ready-result page seeks native results from its floor in rowid
        // order instead of walking every inbox row of the agent. (Its only
        // sort is the per-row nearest-lineage pick over at most 65 branches.)
        for sql in [super::ready_native_page_sql(), super::native_unsettled_floor_sql()] {
            let ready = plan(&conn, &sql, params!["", "", 0, 64]);
            assert!(ready.first().is_some_and(|detail|
                detail.starts_with("SEARCH i USING INDEX inbox_native_results (agent_id=? AND rowid>?)")), "{ready:?}");
        }
        // In-place upgrade on an existing Store lacking tasks_active_model_child
        // must add the partial index and keep reads bounded over 4,096 historical rows.
        let conn = Connection::open_in_memory().unwrap();
        crate::migrations::run_migrations(&conn).unwrap();
        conn.execute_batch("DROP INDEX tasks_active_model_child").unwrap();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4096)
             INSERT INTO tasks(task_id, data, created_at, updated_commit_seq)
             SELECT printf('hist-%04d', i),
                    json_object('task_id', printf('hist-%04d', i), 'kind', 'native.bash',
                                'state', json_object('status', 'completed'), 'memos', json_object()),
                    printf('2026-01-01T00:%02d:%02dZ', (i/60)%60, i%60), i
               FROM n;",
        )
        .unwrap();
        conn.execute(
            r#"INSERT INTO tasks(task_id, data, created_at, updated_commit_seq)
             VALUES('mc-1', '{"task_id":"mc-1","kind":"model.child","state":{"status":"pending"},"memos":{}}',
                    '2026-01-02T00:00:00Z', 5000)"#,
            [],
        )
        .unwrap();
        crate::migrations::run_migrations(&conn).unwrap();
        let details = plan(&conn, super::QUEUED_MODEL_CHILD_FIRST_SQL, params![32]);
        assert!(details.iter().any(|line| line.contains("tasks_active_model_child")), "{details:?}");
        assert!(!details.iter().any(|line| line.contains("TEMP B-TREE")), "{details:?}");
        // Scanning all 4096 historical rows cannot finish within 2000 VM ops.
        conn.progress_handler(2000, Some(|| true));
        let found: Vec<String> = conn
            .prepare(super::QUEUED_MODEL_CHILD_FIRST_SQL)
            .unwrap()
            .query_map(params![32], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        conn.progress_handler(0, None::<fn() -> bool>);
        assert_eq!(found.len(), 1);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&found[0]).unwrap()["task_id"], "mc-1");
    }
}
