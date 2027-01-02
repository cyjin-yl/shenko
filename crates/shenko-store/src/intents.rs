//! Recoverable consumption of S1, on the existing ledger mutation line.
//! Dispatch is a projection of committed records, never of a broadcast.
use crate::{Store, memory::{MemoryEntry, read_memory_intent, same_locator, same_memory_object, MEMORY_OP_SAVE}};
use anyhow::{Context as _, Result, ensure};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shenko_types::{
    commit::CommitRef,
    error::ShenkoError,
    ids::*,
    object::{Digest, ObjectRef},
    output::OutputAction,
    subject::*,
    task::*,
};

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS subject_intent_steps(step_id TEXT PRIMARY KEY, migration TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS subject_intents(
 intent_id TEXT PRIMARY KEY, step_id TEXT NOT NULL, agent_id TEXT NOT NULL,
 kind TEXT NOT NULL, contract TEXT NOT NULL, payload TEXT NOT NULL, decision_ref TEXT NOT NULL,
 state TEXT NOT NULL, owner TEXT, revision INTEGER NOT NULL DEFAULT 0,
 created_seq INTEGER NOT NULL, updated_seq INTEGER NOT NULL, result_ref TEXT);
CREATE INDEX IF NOT EXISTS subject_intents_ready ON subject_intents(state,kind,created_seq,intent_id);
CREATE INDEX IF NOT EXISTS subject_intents_agent_revision ON subject_intents(agent_id,updated_seq);
CREATE INDEX IF NOT EXISTS subject_intents_publication ON subject_intents(agent_id,intent_id) WHERE kind='publication';
CREATE INDEX IF NOT EXISTS subject_intents_continued_child ON subject_intents(kind,json_extract(payload,'$.definition.kind'),json_extract(payload,'$.definition.input.continued_from'));
CREATE INDEX IF NOT EXISTS subject_intents_participation ON subject_intents(agent_id,contract,created_seq) WHERE contract='subject.participation/v1';
CREATE TABLE IF NOT EXISTS subject_dispatch_owner(singleton INTEGER PRIMARY KEY CHECK(singleton=1), owner TEXT NOT NULL);
"#;

/// Automatic KV resource-share policy dispatched by the subject runtime.
/// Distinguishes why a `subject_intents` row is `blocked` (#248):
/// - `Unbound` (0): no bound dispatcher / capability not installed; never dispatched.
/// - `DispatchedRefused` (1): dispatched to an executor/broker and refused after attempt.
/// - `PreDispatchRefused` (2): bound executor rejected invalid payload or stale revision
///   before applying any external mutation (tool is installed; no mutation occurred).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntentDispatchEvidence {
    Unbound = 0,
    DispatchedRefused = 1,
    PreDispatchRefused = 2,
}

impl IntentDispatchEvidence {
    pub const fn as_sql_i64(self) -> i64 {
        self as i64
    }

    pub const fn as_archive_str(self) -> &'static str {
        match self {
            Self::Unbound => "0",
            Self::DispatchedRefused => "1",
            Self::PreDispatchRefused => "2",
        }
    }

    /// Infer reliable dispatch evidence for legacy rows/archives that predate
    /// the `dispatch_attempted` column. When evidence is absent or ambiguous,
    /// stay conservative (`Unbound`) rather than inventing a refusal fact.
    pub fn from_legacy_blocked(contract: &str, result_ref: Option<&str>) -> Self {
        if contract != RESOURCE_SHARE_CONTRACT {
            return Self::Unbound;
        }
        let Some(reason) = result_ref else {
            return Self::Unbound;
        };
        if reason.starts_with("resource-share refused:") {
            Self::DispatchedRefused
        } else if reason.starts_with("resource-share target revision changed:")
            || reason.starts_with("resource-share intent has no typed preferences")
            || reason.starts_with("resource-share payload identity or kind differs")
        {
            Self::PreDispatchRefused
        } else {
            Self::Unbound
        }
    }
}

pub const RESOURCE_SHARE_CONTRACT: &str = "shenko.policy/resource-share/1";
pub const TASK_CANCEL_CONTRACT: &str = "shenko.task-cancel/1";

/// 冻结和 S1 核验使用同一授权身份，不能仅凭两个派生副本相等就接纳。
pub fn model_child_reply_grant_id(task_id: EntityId, target_kind: &str) -> EntityId {
    crate::derived_id("shenko.model-child.reply-grant", &[&task_id.to_string(), target_kind])
}

/// Read the selector identity without replacing any of the frozen transport,
/// credential, revision or physical-resource fields. The broker owns the typed
/// provider contract; Store compares the complete admitted JSON binding.
fn child_binding_profile_id(binding: &serde_json::Value) -> Option<&str> {
    match binding.get("kind")?.as_str()? {
        "local" => Some("local.openai.chat_completions"),
        "anthropic" => Some("anthropic.messages"),
        "stub" => Some("provider.unavailable"),
        "profile" => binding.pointer("/profile/profile_id")?.as_str(),
        _ => None,
    }
}

/// The operation a subject memory intent names.
fn memory_intent_operation(kind: MemoryIntentKind) -> &'static str {
    match kind {
        MemoryIntentKind::Save => "save",
        MemoryIntentKind::Correct => "correct",
        MemoryIntentKind::Forget => "forget",
        MemoryIntentKind::Recall => "recall",
    }
}

fn validate_memory_metadata(intent: &MemoryIntent) -> Result<(), ShenkoError> {
    if intent.knowledge_kind.as_ref().is_some_and(|kind| {
        kind.trim().is_empty() || kind.len() > 64
    }) {
        return Err(ShenkoError::conflict("memory knowledge_kind must be 1..=64 bytes"));
    }
    if intent.applicability.as_ref().is_some_and(|value| value.len() > 1024) {
        return Err(ShenkoError::conflict("memory applicability exceeds 1024 bytes"));
    }
    if intent.sources.len() > 16
        || intent.sources.iter().any(|source| source.trim().is_empty() || source.len() > 512)
    {
        return Err(ShenkoError::conflict(
            "memory sources allow at most 16 non-empty 512-byte references",
        ));
    }
    if intent.page.as_deref().is_some_and(|page| crate::memory_page_path(page).is_none()) {
        return Err(ShenkoError::conflict("memory page is not a usable page name"));
    }
    Ok(())
}

/// The event ids in one source of a note: a whole one anywhere, and the first
/// eight digits of one where the text says that they are an event.
fn cited_events(source: &str) -> Vec<String> {
    let mut said = false;
    let mut ids = Vec::new();
    for word in source.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_').filter(|word| !word.is_empty()) {
        let word = word.to_ascii_lowercase();
        if word.parse::<EntityId>().is_ok()
            || said && word.len() == 8 && word.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            ids.push(word);
        } else {
            said = matches!(word.as_str(), "event" | "events" | "event_id" | "event_ids" | "事件");
        }
    }
    ids
}

/// The pictures of the messages that a note names by event id: the note is
/// found again when the same picture comes.
fn cited_pictures(tx: &Transaction<'_>, agent: &str, sources: &[String]) -> Result<Vec<String>, ShenkoError> {
    let mut pictures = Vec::new();
    let mut find = tx.prepare_cached(
        "SELECT data FROM inbox_events WHERE event_id>=?1 AND event_id<?2 AND agent_id=?3 LIMIT 2",
    ).map_err(crate::store::storage_error)?;
    for id in sources.iter().flat_map(|source| cited_events(source)) {
        let rows = find.query_map([id.as_str(), &format!("{id}~"), agent], |row| row.get::<_, String>(0))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(crate::store::storage_error)?;
        // Eight digits that fit two messages name neither.
        let [data] = rows.as_slice() else { continue };
        let event: serde_json::Value = serde_json::from_str(data)?;
        for (number, picture) in crate::attached_files(&event["payload"]) {
            if picture
                && !pictures.iter().any(|known| known == number)
                && !sources.iter().any(|source| source.contains(number))
            {
                pictures.push(number.to_owned());
            }
        }
    }
    Ok(pictures)
}

/// Validate the dedicated subject representation before changing either row.
/// Missing or unusable request bindings are local refusals; database failures
/// still abort the transaction rather than being reported as a settled item.
fn subject_memory_entry(
    tx: &Transaction<'_>,
    id: EntityId,
    agent: &str,
    contract: &str,
    payload: &str,
) -> Result<MemoryEntry, ShenkoError> {
    let intent: MemoryIntent = serde_json::from_str(payload)
        .map_err(|error| ShenkoError::conflict(format!("invalid subject memory payload: {error}")))?;
    if intent.kind != MemoryIntentKind::Save {
        return Err(ShenkoError::conflict(format!(
            "subject memory settlement owns the 'save' operation only; this intent names '{}'",
            memory_intent_operation(intent.kind),
        )));
    }
    if contract != "shenko.memory/sqlite-save/1" || intent.intent_id != id {
        return Err(ShenkoError::conflict("subject memory contract or intent identity differs"));
    }
    let stored = read_memory_intent(tx, id)?
        .ok_or_else(|| ShenkoError::not_found("subject memory request binding"))?;
    let request = stored.record;
    if request.kind != MEMORY_OP_SAVE || request.state != "accepted"
        || request.agent_id.to_string() != agent || request.entry_id != Some(id)
        || request.scope != intent.scope || request.supersedes_entry_id != intent.supersedes_entry_id
        || request.knowledge_kind != intent.knowledge_kind.as_deref().unwrap_or("note")
        || request.applicability != intent.applicability
        || request.sources != intent.sources
        || request.base_revision.is_some()
    {
        return Err(ShenkoError::conflict("subject memory request binding differs"));
    }
    let object = intent.content_ref.as_ref()
        .ok_or_else(|| ShenkoError::conflict("subject memory intent has no content binding"))?;
    if !same_locator(Some(object), request.content_ref.as_deref())
        || stored.content_ref.as_ref().is_some_and(|binding| !same_memory_object(binding.as_ref(), Some(object)))
        || object.bytes != request.content.len() as u64
        || object.digest != Digest::blake3(request.content.as_bytes())
    {
        return Err(ShenkoError::conflict("subject memory content differs from its sealed request"));
    }
    let occupied: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM memory_entries WHERE entry_id=?1)",
        [id.to_string()], |row| row.get(0),
    ).map_err(crate::store::storage_error)?;
    if occupied {
        return Err(ShenkoError::conflict("subject memory entry identity is already in use"));
    }
    Ok(MemoryEntry {
        entry_id: id, agent_id: request.agent_id, kind: request.knowledge_kind,
        content: request.content, scope: request.scope,
        source: Some(if intent.sources.is_empty() {
            format!("subject-intent:{id}")
        } else {
            let mut sources = intent.sources.clone();
            sources.extend(cited_pictures(tx, agent, &intent.sources)?);
            sources.join(",")
        }), source_ref: None,
        applicability: request.applicability, confidence: request.confidence,
        record_revision: 0, created_at_ms: request.created_at_ms, updated_commit_seq: None,
        deleted: false, superseded_by: None, supersedes: request.supersedes_entry_id,
        git_commit: None,
        git_path: intent.page.as_deref().and_then(crate::memory_page_path),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommittedIntent {
    pub intent_id: EntityId,
    pub step_id: EntityId,
    pub kind: String,
    pub contract: String,
    pub payload: serde_json::Value,
    pub state: String,
    pub owner: Option<String>,
    pub revision: u64,
    pub result_ref: Option<String>,
}

/// Current execution facts, not the status claimed by a model or raw payload.
#[derive(Debug)]
pub struct SubjectCallEvidence {
    pub kind: String,
    pub contract: String,
    pub dispatch_state: String,
    pub result_ref: Option<String>,
    pub task_state: Option<String>,
    pub task_revision: Option<u64>,
    pub task_aborted: bool,
    /// Why the native dispatcher parked the task, when it is parked.
    pub task_park: Option<String>,
    pub has_any_operation: bool,
    /// An operation of this call has not ended yet.
    pub has_open_operation: bool,
    pub in_active_branch: bool,
    pub latest_reconciliation_state: Option<String>,
    pub memory_state: Option<String>,
    pub operation: Option<shenko_types::operation::OperationRecord>,
    pub task_result: Option<TaskResult>,
}

/// Where one committed step sits in the replay order: by receiving commit, then by step number across branches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CommittedPosition {
    pub seq: u64,
    pub step_no: u64,
    pub step_id: EntityId,
}

struct SubjectDispatcherPlan {
    rows: Vec<crate::cognition_archive::CognitionRow>,
    old_steps: Vec<(SubjectStep, SubjectBranchHead, Option<StepDecision>)>,
    /// Decisions read for this plan that hold no obligation.
    free: Vec<(String, String)>,
}

type DispatcherSnapshot = (Vec<crate::cognition_archive::CognitionRow>, Vec<(String, String)>);

/// Inbox events are append-only evidence; obligation validation only asks
/// whether a referenced origin event still exists. New messages arriving
/// during the read-only validation therefore do not force another pass.
fn dispatcher_recovery_unchanged(
    planned: &[crate::cognition_archive::CognitionRow],
    current: &[crate::cognition_archive::CognitionRow],
) -> bool {
    if !planned.iter().filter(|row| row.table != "inbox_events")
        .eq(current.iter().filter(|row| row.table != "inbox_events"))
    {
        return false;
    }
    let current_events: std::collections::HashSet<&str> = current.iter()
        .filter(|row| row.table == "inbox_events")
        .map(|row| row.key.as_str()).collect();
    planned.iter().filter(|row| row.table == "inbox_events")
        .all(|row| current_events.contains(row.key.as_str()))
}

impl Store {
    pub fn subject_call_evidence(
        &self,
        scope_id: EntityId,
        call_id: EntityId,
    ) -> Result<Option<SubjectCallEvidence>, shenko_types::error::ShenkoError> {
        let conn = self.ledger.conn.lock();
        let row = conn.query_row(
            "SELECT i.kind, i.contract, i.state, i.result_ref,
                    s.branch_id, s.step_no,
                    (h.branch_id = s.branch_id),
                    json_extract(t.data,'$.state.status'),
                    json_extract(t.data,'$.task_revision'),
                    (json_extract(t.data,'$.abort_request') IS NOT NULL),
                    EXISTS(
                        SELECT 1 FROM operations o2
                        WHERE o2.operation_id = i.intent_id
                           OR json_extract(o2.data,'$.task_id') = +i.intent_id
                    ),
                    (SELECT rc.state FROM reconciliation_cases rc
                     WHERE rc.operation_id = o.operation_id
                     ORDER BY rc.created_commit_seq DESC, rc.rowid DESC LIMIT 1),
                    m.state, o.data, r.data,
                    json_extract(t.data,'$.memos.native_park'),
                    EXISTS(
                        SELECT 1 FROM operations o3
                        WHERE (o3.operation_id = i.intent_id
                           OR json_extract(o3.data,'$.task_id') = +i.intent_id)
                          AND json_extract(o3.data,'$.state') IS NOT 'resolved'
                    )
             FROM subject_intents i
             JOIN subject_steps s ON s.step_id=i.step_id
             LEFT JOIN subject_branch_heads h ON h.agent_id=i.agent_id
             LEFT JOIN tasks t ON t.task_id=i.intent_id
             LEFT JOIN memory_intents m ON m.intent_id=i.intent_id
             LEFT JOIN operations o ON o.operation_id=CASE WHEN i.kind='publication'
                 THEN i.intent_id ELSE json_extract(t.data,'$.memos.native_operation_id') END
             LEFT JOIN task_results r ON r.task_id=i.intent_id AND r.kind='native_child'
             WHERE i.intent_id=?1",
            params![call_id.to_string()],
            |row| Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, Option<bool>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<u64>>(8)?,
                row.get::<_, Option<bool>>(9)?,
                row.get::<_, bool>(10)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, Option<String>>(13)?,
                row.get::<_, Option<String>>(14)?,
                row.get::<_, Option<String>>(15)?,
                row.get::<_, bool>(16)?,
            )),
        ).optional().map_err(crate::store::storage_error)?;
        let Some((
            kind, contract, dispatch_state, result_ref,
            step_branch_id, step_no, in_active_branch,
            task_state, task_revision, task_aborted, has_any_operation,
            latest_reconciliation_state, memory_state, operation, result, task_park,
            has_open_operation,
        )) = row else {
            return Ok(None);
        };
        let step_branch_id: EntityId = step_branch_id.parse().map_err(crate::store::storage_error)?;
        let step_no = u64::try_from(step_no).map_err(crate::store::storage_error)?;
        let visible = if step_branch_id == scope_id {
            true
        } else {
            self.branch_lineage(&conn, scope_id)?
                .into_iter()
                .any(|segment| {
                    segment.branch_id == step_branch_id
                        && segment.max_step_no.is_none_or(|max| step_no <= max)
                })
        };
        if !visible {
            return Ok(None);
        }
        Ok(Some(SubjectCallEvidence {
            kind,
            contract,
            dispatch_state,
            result_ref,
            task_state,
            task_revision,
            task_aborted: task_aborted.unwrap_or(false),
            task_park,
            has_any_operation,
            has_open_operation,
            in_active_branch: in_active_branch.unwrap_or(true),
            latest_reconciliation_state,
            memory_state,
            operation: operation.map(|data| serde_json::from_str(&data)).transpose()?,
            task_result: result.map(|data| serde_json::from_str(&data)).transpose()?,
        }))
    }

    /// Same SQL transaction as decision, dispositions, head and successor.
    pub(crate) fn enqueue_subject_intents(
        &self,
        tx: &Transaction<'_>,
        head: &SubjectBranchHead,
        step: &SubjectStep,
        decision: &StepDecision,
        commit: CommitRef,
        historical: bool,
    ) -> Result<(), shenko_types::error::ShenkoError> {
        use shenko_types::error::ShenkoError;
        let decision_ref = step
            .decision_ref
            .as_ref()
            .ok_or_else(|| ShenkoError::conflict("missing S1 decision"))?;
        // Historical postcommit actions had no reliable completion marker. Keep
        // them discoverable, but do NOT silently turn them into fresh effects.
        let state = if historical { "unknown" } else { "ready" };
        let insert = |id: EntityId,
                      kind: &str,
                      contract: &str,
                      payload: serde_json::Value|
         -> Result<(), ShenkoError> {
            tx.execute("INSERT INTO subject_intents(intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,created_seq,updated_seq,result_ref) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?9,?10)",
                params![id.to_string(),step.step_id.to_string(),head.agent_id.to_string(),kind,contract,
                payload.to_string(),serde_json::to_string(decision_ref)?,state,commit.seq.0 as i64,
                historical.then_some("pre-dispatch-ledger: reconcile original postcommit effects")]).map_err(|e|ShenkoError::storage(e.to_string()))?;
            Ok(())
        };
        for intent in &decision.memory_intents {
            validate_memory_metadata(intent)?;
            insert(
                intent.intent_id,
                "memory",
                "shenko.memory/sqlite-save/1",
                serde_json::to_value(intent)?,
            )?;
            if !historical && matches!(intent.kind, MemoryIntentKind::Save) {
                let object = intent
                    .content_ref
                    .as_ref()
                    .ok_or_else(|| ShenkoError::conflict("memory intent missing content"))?;
                let bytes = self.cas.read_object(&object.digest)?;
                if bytes.len() as u64 != object.bytes || Digest::blake3(&bytes) != object.digest {
                    return Err(ShenkoError::ObjectClosureIncomplete { missing_count: 1 });
                }
                let content =
                    String::from_utf8(bytes).map_err(|e| ShenkoError::conflict(e.to_string()))?;
                // The subject's dedicated memory fact: the operation is
                // 'save', the knowledge kind is the open 'note' vocabulary,
                // and there is intentionally no library binding sidecar —
                // the subject settles its own memory in one ledger
                // transaction (dedicated representation).
                tx.execute("INSERT INTO memory_intents(intent_id,agent_id,kind,knowledge_kind,scope,content,content_ref,entry_id,supersedes_entry_id,applicability,sources,state,created_at_ms,updated_at_ms) VALUES(?1,?2,'save',?3,?4,?5,?6,?1,?7,?8,?9,'accepted',?10,?10)",
                    params![intent.intent_id.to_string(),head.agent_id.to_string(),intent.knowledge_kind.as_deref().unwrap_or("note"),intent.scope,content,object.locator,intent.supersedes_entry_id.map(|id|id.to_string()),intent.applicability,serde_json::to_string(&intent.sources)?,chrono::Utc::now().timestamp_millis()]).map_err(|e|ShenkoError::storage(e.to_string()))?;
            }
        }
        let native_plan = (decision.output.schema_version == 6 && !historical)
            .then(|| self.native_plan(decision)).transpose()?;
        for intent in &decision.delegated_task_intents {
            if !historical && intent.definition.as_ref().is_some_and(|definition| definition.kind == "model.child") {
                self.validate_model_child_intent(tx, head, step, decision, intent, commit)?;
            }
            let contract = intent.definition.as_ref().map_or_else(
                || "shenko.task/delegation-queue/1".to_string(),
                |definition| {
                    format!(
                        "shenko.task/native/{}/{}",
                        definition.kind, definition.definition_version
                    )
                },
            );
            insert(
                intent.intent_id,
                "delegation",
                &contract,
                serde_json::to_value(intent)?,
            )?;
            if !historical {
                // A durable handoff is NOT a claim that a child/seat has run.
                let mut task = self.intent_task(head, step, intent.intent_id, "delegation", commit);
                if let Some(definition) = &intent.definition {
                    if let Some(plan) = &native_plan {
                        let name = decision.output.controls.iter().find(|c| c.action_id == intent.intent_id)
                            .and_then(|c| c.tool_call.as_ref()).map(|c| c.name.as_str());
                        let executor = name.and_then(|name| shenko_types::tool::resolve_tool(&plan.offered_tools, name).ok())
                            .map(|t| &t.executor);
                        let Some(shenko_types::tool::ToolExecutor::Native { kind, definition_version, implementation }) = executor else {
                            return Err(ShenkoError::conflict("native delegation requires its S0 implementation"));
                        };
                        if kind != &definition.kind || *definition_version != definition.definition_version {
                            return Err(ShenkoError::conflict("native task definition differs from S0"));
                        }
                        task.implementation_ref = implementation.clone();
                    }
                    task.kind = definition.kind.clone();
                    task.definition_version = definition.definition_version;
                    task.memos.insert(
                        "native_input".into(),
                        serde_json::Value::String("subject_decision".into()),
                    );
                    if let Some(explicit_title) = definition
                        .input
                        .get("title")
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| definition.input.pointer("/spec/title").and_then(serde_json::Value::as_str))
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                    {
                        task.set_title(Some(explicit_title));
                    }
                }
                insert_task(tx, &task, commit)?;
                tx.execute(
                    "UPDATE subject_intents SET state='settled',result_ref=?2 WHERE intent_id=?1",
                    params![
                        intent.intent_id.to_string(),
                        format!("task:{}:pending", intent.intent_id)
                    ],
                )
                .map_err(|e| ShenkoError::storage(e.to_string()))?;
            }
        }
        for intent in &decision.publication_intents {
            insert(
                intent.intent_id,
                "publication",
                // The Store keeps a channel-agnostic publication contract.
                // The platform action, its parameters and its acceptance
                // predicate belong to the channel plugin and travel with the
                // operation it arms.
                crate::channel::CHANNEL_PUBLISH_CONTRACT,
                serde_json::to_value(intent)?,
            )?;
            if !historical {
                insert_task(
                    tx,
                    &self.intent_task(head, step, intent.intent_id, "subject_publication", commit),
                    commit,
                )?;
            }
        }
        // An authored dialogue message is a REAL delivery: it is bound to the
        // endpoint it addresses and placed in that endpoint's inbox inside
        // the same transaction as the decision. It is never left blocked for
        // a missing dispatcher.
        for intent in &decision.child_dialogue_intents {
            insert(
                intent.intent_id,
                "dialogue",
                crate::child::CHILD_DIALOGUE_CONTRACT,
                serde_json::to_value(intent)?,
            )?;
            if !historical {
                match deliver_child_dialogue(tx, head, step, intent, commit)? {
                    DialogueOutcome::Delivered { target_task_id, target_revision } => {
                        tx.execute(
                            "UPDATE subject_intents SET state='claimed',result_ref=?2 \
                             WHERE intent_id=?1",
                            params![
                                intent.intent_id.to_string(),
                                format!("delivered to task:{target_task_id} at revision:{target_revision}")
                            ],
                        )
                        .map_err(|error| ShenkoError::storage(error.to_string()))?;
                    }
                    DialogueOutcome::Late(reason) => {
                        // The endpoint is gone or was cancelled. The message
                        // stays a durable fact with an honest deterministic
                        // non-delivery outcome; it is never delivered to a
                        // newer authority and has no external effect uncertainty.
                        tx.execute(
                            "UPDATE subject_intents SET state='undelivered',result_ref=?2 \
                             WHERE intent_id=?1",
                            params![intent.intent_id.to_string(), reason],
                        )
                        .map_err(|error| ShenkoError::storage(error.to_string()))?;
                    }
                }
            }
        }
        for intent in &decision.policy_intents {
            // The semantic wait policy is handled by the Store itself: it is
            // settled with the exact receipt of this step. The other policy
            // contracts have no installed dispatcher and stay blocked.
            let contract = match &intent.kind {
                shenko_types::subject::PolicyKind::SemanticWait { .. } => {
                    crate::semantic_wait::SEMANTIC_WAIT_CONTRACT
                }
                PolicyKind::Participation { .. } => crate::channel::PARTICIPATION_CONTRACT,
                PolicyKind::ObligationTerminal { .. } => crate::subject_state::OBLIGATION_TERMINAL_CONTRACT,
                PolicyKind::ResourceShare if intent.resource_share.is_some() => RESOURCE_SHARE_CONTRACT,
                _ => "unbound/policy/1",
            };
            insert(
                intent.intent_id,
                "policy",
                contract,
                serde_json::to_value(intent)?,
            )?;
            if let PolicyKind::Participation { spec, target } = &intent.kind {
                if decision.output.schema_version != 6 { return Err(ShenkoError::conflict("参与约定需要原生 S1")); }
                let receipt = serde_json::json!({"state":spec.state,"event_id":spec.event_id,"target":target,"commit":commit});
                tx.execute("UPDATE subject_intents SET state='settled',result_ref=?2 WHERE intent_id=?1",
                    params![intent.intent_id.to_string(),receipt.to_string()]).map_err(crate::store::storage_error)?;
            }
        }
        for control in &decision.output.controls {
            if let OutputAction::TaskCancel { spec } = &control.action {
                insert(
                    control.action_id,
                    "task_cancel",
                    TASK_CANCEL_CONTRACT,
                    serde_json::to_value(spec)?,
                )?;
            }
        }
        // The subject's own obligations and attention decision are durable
        // commitments, not notes: they are written in the SAME transaction
        // as the decision that authored them, so a crash cannot lose a
        // promise the subject already made.
        for obligation in &decision.pending_obligations {
            if obligation.obligation_id == EntityId::nil() {
                if historical {
                    // A historical decision predates obligation identities.
                    // Keep it discoverable; never invent an identity.
                    continue;
                }
                return Err(ShenkoError::conflict("obligation without an identity"));
            }
            if historical {
                let existing: Option<(String, String, Option<String>, String, Option<String>, String, Option<String>, String, u64, String)> = tx.query_row(
                    "SELECT agent_id,step_id,origin_event_id,description,depends_on_task_id,resume_condition,due_at,decision_ref,created_seq,state
                     FROM subject_obligations WHERE obligation_id=?1", [obligation.obligation_id.to_string()],
                    |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?,row.get(6)?,row.get(7)?,row.get(8)?,row.get(9)?)),
                ).optional().map_err(crate::store::storage_error)?;
                if let Some(row) = existing {
                    if row.0 != head.agent_id.to_string() || row.1 != step.step_id.to_string()
                        || row.2 != obligation.origin_event_id.map(|id| id.to_string())
                        || row.3 != obligation.description
                        || row.4 != obligation.depends_on_task_id.map(|id| id.to_string())
                        || row.5 != obligation.resume_condition || row.6 != obligation.due_at.map(|due| due.to_rfc3339())
                        || serde_json::from_str::<ObjectRef>(&row.7)? != *decision_ref || row.8 != commit.seq.0
                        || !matches!(row.9.as_str(), "open" | "completed" | "cancelled")
                    {
                        return Err(ShenkoError::conflict("historical obligation creation identity diverges"));
                    }
                    // Reconstruct the materialization marker without reopening
                    // an exact creation that a later S1 already retired.
                    continue;
                }
            }
            tx.execute(
                "INSERT INTO subject_obligations
                    (obligation_id,agent_id,step_id,origin_event_id,description,
                     depends_on_task_id,resume_condition,due_at,state,decision_ref,
                     created_seq,updated_seq)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,'open',?9,?10,?10)",
                params![
                    obligation.obligation_id.to_string(),
                    head.agent_id.to_string(),
                    step.step_id.to_string(),
                    obligation.origin_event_id.map(|id| id.to_string()),
                    obligation.description,
                    obligation.depends_on_task_id.map(|id| id.to_string()),
                    obligation.resume_condition,
                    obligation.due_at.map(|due| due.to_rfc3339()),
                    serde_json::to_string(decision_ref)?,
                    commit.seq.0 as i64,
                ],
            )
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        }
        if let Some(policy) = &decision.attention_policy {
            let queue_cursor: Option<i64> = if historical {
                None
            } else {
                Some(tx.query_row(
                    "SELECT COALESCE(MAX(rowid),0) FROM inbox_events WHERE agent_id=?1",
                    params![head.agent_id.to_string()],
                    |row| row.get(0),
                ).map_err(|e| ShenkoError::storage(e.to_string()))?)
            };
            tx.execute(
                "INSERT INTO subject_attention_policies
                    (intent_id,agent_id,step_id,state,sources,reason,review_after,
                     decision_ref,queue_cursor,phase,tasks,penetration,created_seq,updated_seq)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?13)",
                params![
                    policy.intent_id.to_string(),
                    head.agent_id.to_string(),
                    step.step_id.to_string(),
                    serde_json::to_string(&policy.state)?,
                    serde_json::to_string(&policy.sources)?,
                    policy.reason,
                    policy.review_after.map(|review| review.to_rfc3339()),
                    serde_json::to_string(decision_ref)?,
                    queue_cursor,
                    policy.phase.as_ref().map(serde_json::to_string).transpose()?,
                    serde_json::to_string(&policy.tasks)?,
                    policy.penetration.as_ref().map(serde_json::to_string).transpose()?,
                    commit.seq.0 as i64,
                ],
            )
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        }
        if !historical {
            // An intent whose capability is not installed is not SILENTLY
            // refused: nothing was dispatched (deterministic non-execution,
            // zero external side-effect uncertainty), while `state='blocked'`
            // keeps it listed in `unbound_subject_intents` so the subject sees
            // what is missing and may install it or carry the intent forward (G57).
            tx.execute("UPDATE subject_intents SET state='blocked',result_ref='capability not installed: this installation has no dispatcher for the frozen contract; the subject may install it or carry the intent forward' WHERE step_id=?1 AND ((kind IN ('dialogue','policy') AND contract NOT IN (?2,?3,?4,?5,?6)) OR (kind='memory' AND json_extract(payload,'$.kind')!='save'))",params![step.step_id.to_string(),crate::semantic_wait::SEMANTIC_WAIT_CONTRACT,crate::child::CHILD_DIALOGUE_CONTRACT,crate::subject_state::OBLIGATION_TERMINAL_CONTRACT,crate::channel::PARTICIPATION_CONTRACT,RESOURCE_SHARE_CONTRACT]).map_err(|e|ShenkoError::storage(e.to_string()))?;
        }
        // The subject's explicit acceptance of an unknown external effect is
        // committed with the decision itself (X11): it turns the
        // durable case to `acknowledged_unknown` and points it at THIS
        // sealed decision, so the actor, the reading and its reason pointers
        // are one immutable fact. It never marks the operation resolved, and
        // an imported historical decision never acknowledges on a peer's
        // behalf: the case rows are local reconciliation coordination, and
        // imported provenance grants no authority here.
        if !historical {
            for acknowledgement in &decision.unknown_acknowledgements {
                self.acknowledge_unknown_effect(
                    tx,
                    head.agent_id,
                    acknowledgement,
                    decision_ref,
                    commit,
                )?;
            }
        }
        tx.execute(
            "INSERT INTO subject_intent_steps(step_id,migration) VALUES(?1,?2)",
            params![
                step.step_id.to_string(),
                if historical {
                    "historical-reconcile"
                } else {
                    "S1-native-v1"
                }
            ],
        )
        .map_err(|e| ShenkoError::storage(e.to_string()))?;
        Ok(())
    }

    fn intent_task(
        &self,
        head: &SubjectBranchHead,
        step: &SubjectStep,
        id: EntityId,
        kind: &str,
        commit: CommitRef,
    ) -> TaskRecord {
        TaskRecord {
            record_schema_version: 1,
            task_id: id,
            task_revision: TaskRevision(0),
            record_revision: RecordRevision(0),
            agent_id: head.agent_id,
            conversation_id: head.agent_id,
            owner: TaskOwner::Task {
                id: head.subject_root_task_id,
            },
            background: false,
            kind: kind.into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: EntityId::nil(),
                artifact_digest: Digest::blake3(include_bytes!("intents.rs")),
                registry_revision: 1,
            },
            input_ref: step.decision_ref.clone().expect("validated decision"),
            state: TaskState::Pending {
                checkpoint_ref: None,
            },
            abort_request: None,
            memos: serde_json::Map::from_iter([("intent_id".into(), serde_json::json!(id))]),
            residual_case_ids: vec![],
            created_by_step_id: Some(step.step_id),
            dispatch_eligibility: DispatchEligibility::Ready,
            no_progress_crashes: 0,
            first_run_at: None,
            terminal_at: None,
            created_commit: commit,
            updated_commit: commit,
        }
    }

    /// 只有让出推理后明确允许无答复续跑的原始终态回执才是例外。
    /// S1 使用事务内读到的任务，不能再次取得 ledger 锁或改用当前运行时的配置。
    pub fn model_child_answer_optional(&self, previous: &TaskRecord) -> Result<bool, ShenkoError> {
        let TaskState::Terminal { outcome_ref } = &previous.state else { return Ok(false) };
        if previous.kind != crate::external::MODEL_CHILD_KIND
            || previous.abort_request.is_some()
            || !previous.memos.contains_key(crate::child::NATIVE_GENERATION_YIELD)
            || outcome_ref.codec.name != "model-child-result" || outcome_ref.codec.major != 1
        {
            return Ok(false);
        }
        let result = self.read_model_child_object(outcome_ref).map_err(crate::store::storage_error)?;
        let id = serde_json::to_value(previous.task_id)?;
        // model-child-result 在 termination != NeedsDecision 时顶层 question 恒为 null：
        // 必须额外核对最后一步没有未投递的 ask、没有未结算或已送达未读对话，避免把问题吞掉。
        let last_record_has_question = result["step_records"].as_array()
            .and_then(|rows| rows.last())
            .and_then(|row| row.get("question"))
            .is_some_and(|q| !q.is_null());
        let inherited_question_answered = result["pending_owner_answers"].as_array()
            .is_some_and(|rows| !rows.is_empty());
        let dialogue_clean = result["dialogue"]["undelivered"].as_array().is_some_and(|a| a.is_empty())
            && result["dialogue"]["unsettled"].as_array().is_some_and(|a| a.is_empty());
        Ok(result["schema_version"] == 1 && result["task_id"] == id
            && result["termination"] == "cancelled"
            && result.get("question").is_some_and(serde_json::Value::is_null)
            && (!last_record_has_question || inherited_question_answered)
            && dialogue_clean
            && result["continuation"]["continue_task_id"] == id
            && result["continuation"]["owner_answer_required"] == false)
    }

    fn validate_model_child_intent(
        &self, tx: &Transaction<'_>, head: &SubjectBranchHead, step: &SubjectStep,
        decision: &StepDecision, intent: &DelegationIntent, commit: CommitRef,
    ) -> Result<(), shenko_types::error::ShenkoError> {
        use shenko_types::{
            error::{ErrorScope, ProtocolError, RetryStrategy},
            output::{ModelChildBudget, ModelChildContinuationError},
        };
        let reject = |reason: &str| ShenkoError::Protocol(ProtocolError::new(
            "CONTROL_PROTOCOL_INVALID", ErrorScope::Request, RetryStrategy::NewRevision,
        ).with_details(serde_json::json!({"intent_id": intent.intent_id, "reason": reason})));
        // 冻结契约内部不一致属于完整性/绑定异常，不是模型可自纠的参数错误：
        // 保持严格 Conflict，不退役原步、不触发重新生成（避免确定性失配无限重烧 token）。
        let invalid = || ShenkoError::conflict("model child frozen contract binding mismatch");
        let spec = decision.output.controls.iter().find_map(|control| {
            if control.action_id != intent.intent_id { return None; }
            match &control.action { OutputAction::DelegateModel { spec } => Some(spec.as_ref()), _ => None }
        }).ok_or_else(invalid)?;
        let plan: serde_json::Value = serde_json::from_slice(&self.cas.read_object(&decision.input_plan_ref.digest)?)?;
        let plan_schema = plan.get("schema_version").and_then(serde_json::Value::as_u64);
        let frozen_routes = if matches!(plan_schema, Some(15..=20)) {
            let routes = plan.get("child_provider_bindings")
                .and_then(serde_json::Value::as_array).ok_or_else(invalid)?;
            let mut profiles = std::collections::BTreeSet::new();
            for route in routes {
                if !profiles.insert(child_binding_profile_id(route).ok_or_else(invalid)?) {
                    return Err(invalid());
                }
            }
            Some(routes)
        } else {
            // Older S0 has no explicit routing semantics. Never interpret a
            // newer live registry or an extra JSON field as an old grant.
            if plan.get("child_provider_bindings").is_some() { return Err(invalid()); }
            None
        };
        let selected = match spec.profile_id.as_deref() {
            Some(profile_id) => {
                if profile_id.trim().is_empty() || profile_id.len() > 512
                    || profile_id.chars().any(char::is_control) { return Err(reject("profile_id_invalid")); }
                frozen_routes.ok_or_else(|| reject("profile_not_in_frozen_routes"))?.iter()
                    .find(|binding| child_binding_profile_id(binding) == Some(profile_id))
                    .ok_or_else(|| reject("profile_not_in_frozen_routes"))?
            }
            None => plan.get("provider_binding").ok_or_else(invalid)?,
        };
        let mut binding = selected.clone();
        match binding.get("kind").and_then(serde_json::Value::as_str) {
            Some("local" | "anthropic") => binding["model"] = serde_json::json!(spec.model),
            Some("profile") if binding.get("profile").is_some_and(serde_json::Value::is_object) =>
                binding["profile"]["model_id"] = serde_json::json!(spec.model),
            _ => return Err(invalid()),
        }
        // Defaults do not cap an authored child request. Check its finite
        // budget here; actual provider/resource admission belongs to the broker.
        let budget = ModelChildBudget::resolve(spec);
        if !budget.is_finite() || spec.max_tokens == 0 || budget.max_total_tokens < spec.max_tokens {
            return Err(reject("child_budget_invalid"));
        }
        let definition = intent.definition.as_ref().ok_or_else(invalid)?;
        let input = &definition.input;
        // The frozen child contract version decides how the outbound account
        // was derived when the contract was sealed. Both known versions stay
        // admissible; an unknown version is never reinterpreted.
        let contract_schema = input
            .get("schema_version")
            .and_then(|value| value.as_u64())
            .ok_or_else(invalid)?;
        if !matches!(contract_schema, 2..=4)
            || (contract_schema == 4) != frozen_routes.is_some()
            || input.get("child_provider_bindings") != plan.get("child_provider_bindings")
        {
            return Err(invalid());
        }
        // A continued run may only continue a FINISHED model child of the
        // same subject. Its recorded transcript is reused, so the owner
        // answers a real question instead of starting a second discussion.
        let continuation = if let Some(continued) = spec.continue_task_id {
            // S1 已持有账本锁，沿用当前事务读取，避免重新入锁。
            let previous = crate::child::read_task(tx, continued)
                .map_err(crate::store::storage_error)?
                .filter(|task| task.kind == crate::external::MODEL_CHILD_KIND
                    && task.agent_id == head.agent_id && task.is_terminal())
                .ok_or_else(|| reject("continue_target_not_terminal_model_child"))?;
            Some(previous)
        } else {
            None
        };
        let allow_missing_answer = match continuation.as_ref() {
            Some(previous) => self.model_child_answer_optional(previous)?,
            None => false,
        };
        spec.validate_continuation_with(allow_missing_answer).map_err(|error| reject(match error {
            ModelChildContinuationError::MissingAnswer => "owner_answer_required_for_continuation",
            ModelChildContinuationError::MissingTask => "owner_answer_without_continue_task_id",
        }))?;
        let mut resolved_spec = spec.clone();
        if resolved_spec.system_prompt.is_none() {
            let Some(previous) = continuation.as_ref() else {
                return Err(reject("system_prompt_required"));
            };
            let inherited = self
                .model_child_system_prompt_from_task(previous)
                .map_err(crate::store::storage_error)?;
            resolved_spec.system_prompt = Some(inherited);
        }
        let Some(resolved_prompt) = resolved_spec.system_prompt.as_deref() else {
            return Err(reject("system_prompt_required"));
        };
        if resolved_prompt.trim().is_empty() || resolved_prompt.len() > 64 * 1024 {
            return Err(reject("system_prompt_invalid"));
        }
        if resolved_spec.tools.is_none()
            && let Some(previous) = continuation.as_ref()
        {
            let inherited = self
                .model_child_tools_from_task(previous)
                .map_err(crate::store::storage_error)?;
            if !inherited.is_empty() {
                resolved_spec.tools = Some(inherited);
            }
        }
        for tool in resolved_spec.tools_slice() {
            if tool.kind.is_empty()
                || tool.kind.len() > 128
                || !tool.kind.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
                })
                || tool.definition_version == 0
            {
                return Err(reject("tool_kind_invalid"));
            }
        }
        // The outbound authority of a child is exactly what the delegator
        // granted in the authored control. The contract binds it to the
        // child's own task identity.
        match (&spec.reply_grant, &intent.reply_grant) {
            (None, None) => {}
            (Some(grant), Some(bound)) => {
                // 只有作者给出的账号自相矛盾才可自纠。派生授权错配须保留原步。
                if contract_schema != 2 && grant.contradicts_target_account() {
                    return Err(reject("reply_grant_mismatch"));
                }
                let granted_account = match contract_schema {
                    2 => grant
                        .account
                        .clone()
                        .unwrap_or_else(|| grant.target.kind.clone()),
                    _ => grant.account_namespace().to_string(),
                };
                if bound.task_id != intent.intent_id
                    || bound.target_provider != grant.target.channel
                    || bound.target_account != granted_account
                    || bound.target_conversation != grant.target.id.to_string()
                    || bound.allowed_message_types != grant.allowed_message_types
                    || bound.expires_at != grant.expires_at
                    || bound.reply_to_event_id
                        != grant.reply_to_event_id.unwrap_or_else(EntityId::nil)
                    || bound.grant_id != model_child_reply_grant_id(intent.intent_id, &grant.target.kind)
                {
                    return Err(invalid());
                }
            }
            _ => return Err(invalid()),
        }
        let granted_value = serde_json::to_value(&intent.reply_grant)?;
        // The FrozenStepInput plan reader follows the Subject's coordinated
        // schema cutover (11 -> 12). This line moves with it.
        if !crate::store::admitted_input_plan_schema(
            plan.get("schema_version").and_then(|value| value.as_u64()),
        )
            || plan.get("step_id") != Some(&serde_json::to_value(step.step_id)?)
            || definition.definition_version != 1
            || input.get("task_id") != Some(&serde_json::to_value(intent.intent_id)?)
            || input.get("created_by_step_id") != Some(&serde_json::to_value(step.step_id)?)
            || input.get("software_generation") != Some(&serde_json::to_value(&head.software_generation)?)
            || input.get("provider_binding") != Some(&binding)
            || input.get("spec") != Some(&serde_json::to_value(&resolved_spec)?)
            || input.get("budget") != Some(&serde_json::to_value(&budget)?)
            || input.get("max_tokens").and_then(|value| value.as_u64()) != Some(spec.max_tokens)
            || input.get("continued_from") != Some(&serde_json::to_value(spec.continue_task_id)?)
            || input.get("reply_grant") != Some(&granted_value)
            || input.get("reply_target")
                != Some(&serde_json::to_value(
                    spec.reply_grant.as_ref().map(|grant| &grant.target),
                )?)
            || intent.goal != spec.goal || intent.system_prompt != resolved_prompt
            || intent.model.as_deref() != Some(spec.model.as_str())
            || intent.budget_hint.as_ref().and_then(|budget| budget.max_tokens) != Some(spec.max_tokens)
            || intent.budget_hint.as_ref().and_then(|budget| budget.max_duration_secs).is_some()
            || !intent.capabilities.is_empty()
        {
            return Err(invalid());
        }
        if let Some(mut previous) = continuation {
            let original_budget = self.model_child_budget(&previous)
                .map_err(crate::store::storage_error)?;
            let mut usage = self.model_child_budget_usage_tx(tx, &previous)
                .map_err(crate::store::storage_error)?;
            usage.charge(&original_budget, budget.max_total_tokens, budget.max_tool_calls)
                .map_err(|error| ShenkoError::Protocol(ProtocolError::new(
                    "CONTROL_PROTOCOL_INVALID", ErrorScope::Request, RetryStrategy::NewRevision,
                ).with_details(serde_json::json!({
                    "intent_id": intent.intent_id, "continue_task_id": previous.task_id,
                    "reason": "continuation_budget_exceeded", "message": error.to_string(),
                }))))?;
            let mut reservations = self.model_child_continuation_reservations_tx(tx, &previous)
                .map_err(crate::store::storage_error)?;
            if reservations.insert(intent.intent_id, budget).is_some() {
                return Err(reject("continuation_already_reserved"));
            }
            previous.memos.insert(crate::model_child_budget::CONTINUATION_RESERVATIONS.into(),
                serde_json::to_value(reservations)?);
            previous.record_revision = previous.record_revision.next();
            previous.updated_commit = commit;
            // This old task's revision is a consuming S1 position, so another
            // admitted continuation cannot transfer the same remainder.
            crate::child::write_task(tx, &previous).map_err(crate::store::storage_error)?;
        }
        Ok(())
    }

    /// Admit one child publication through the generic channel publication
    /// path.
    ///
    /// The intent row and its task row are exactly the records the subject's
    /// own S1 publications use, so the installed channel plugin dispatches a
    /// child reply through the same service, with the same durable
    /// publication states, T1 and receipts. The child's own task owns the
    /// publication, so a cancelled child fences it, and the delegating step
    /// stays the authority the channel plugin checks.
    pub fn admit_child_publication(
        &self,
        parent: &TaskRecord,
        intent: &PublicationIntent,
        decision_ref: &ObjectRef,
    ) -> Result<Option<PublicationIntent>> {
        use shenko_types::error::ShenkoError;
        let invalid = || ShenkoError::conflict("child publication is not bound to its granted delegation");
        ensure!(parent.kind == crate::external::MODEL_CHILD_KIND, invalid());
        ensure!(parent.abort_request.is_none() && !parent.is_terminal(), invalid());
        ensure!(!intent.content.trim().is_empty(), invalid());
        let payload_json = serde_json::to_value(intent)?.to_string();
        {
            let conn = self.ledger.conn.lock();
            let existing: Option<String> = conn.query_row(
                "SELECT payload FROM subject_intents WHERE intent_id=?1 AND kind='publication'",
                [intent.intent_id.to_string()], |row| row.get(0)).optional()?;
            if let Some(existing) = existing {
                ensure!(existing == payload_json, "child publication identity already committed with different content");
                return Ok(None);
            }
        }
        let (head, mut position) = self.task_admission_position(parent.task_id,
            format!("publication/{}/create", intent.intent_id))?;
        let expected = position.expected_tasks.first().context("publication parent missing")?;
        let same_invocation = match (&parent.state, &expected.state) {
            (TaskState::Running { invocation_id: old, epoch: old_epoch, .. },
             TaskState::Running { invocation_id, epoch, .. }) => old == invocation_id && old_epoch == epoch && *epoch == head.controller_epoch,
            _ => serde_json::to_value(&parent.state)? == serde_json::to_value(&expected.state)?,
        };
        ensure!(expected.task_revision == parent.task_revision && expected.agent_id == parent.agent_id
            && expected.owner == parent.owner && expected.created_by_step_id == parent.created_by_step_id
            && expected.abort_request.is_none() && !expected.is_terminal() && same_invocation, invalid());
        let current_parent = expected.clone();
        let parent = &current_parent;
        position.reads.append(&mut position.aliases);
        let authority = self.reserve_admission(&head, position, &serde_json::json!({
            "kind":"publication.child_admit", "parent":parent, "intent":intent, "decision_ref":decision_ref,
        }))?;
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            authority.check(&tx, self.capabilities.incarnation, None)?;
                self.check_dispatch_owner(&tx)?;
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT payload FROM subject_intents WHERE intent_id=?1 AND kind='publication'",
                        [intent.intent_id.to_string()],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(data) = existing {
                    ensure!(
                        data == payload_json,
                        "child publication identity already committed with different content"
                    );
                    tx.commit()?;
                    return Ok(None);
                }
                let step_id = parent
                    .created_by_step_id
                    .context("child publication has no delegating step")?;
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                tx.execute(
                    "INSERT INTO subject_intents(intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,created_seq,updated_seq,result_ref) \
                     VALUES(?1,?2,?3,'publication',?4,?5,?6,'ready',?7,?7,NULL)",
                    params![
                        intent.intent_id.to_string(),
                        step_id.to_string(),
                        parent.agent_id.to_string(),
                        crate::channel::CHANNEL_PUBLISH_CONTRACT,
                        payload_json,
                        serde_json::to_string(decision_ref)?,
                        seq.0 as i64
                    ],
                )
                .map_err(|error| ShenkoError::storage(error.to_string()))?;
                let task = TaskRecord {
                    record_schema_version: 1,
                    task_id: intent.intent_id,
                    task_revision: TaskRevision(0),
                    record_revision: RecordRevision(0),
                    agent_id: parent.agent_id,
                    conversation_id: parent.conversation_id,
                    // The publication stays inside the subject's own owner
                    // chain. Owning it by the child task would keep the
                    // child's own completion waiting for a remote send that
                    // the child does not control.
                    owner: parent.owner.clone(),
                    background: false,
                    kind: "subject_publication".into(),
                    definition_version: 1,
                    implementation_ref: ImplementationRef {
                        plugin_id: EntityId::nil(),
                        artifact_digest: Digest::blake3(include_bytes!("intents.rs")),
                        registry_revision: 1,
                    },
                    input_ref: decision_ref.clone(),
                    state: TaskState::Pending {
                        checkpoint_ref: None,
                    },
                    abort_request: None,
                    memos: serde_json::Map::from_iter([
                        ("intent_id".into(), serde_json::json!(intent.intent_id)),
                        ("publication_parent_task_id".into(), serde_json::json!(parent.task_id)),
                        ("publication_parent_task_revision".into(), serde_json::json!(parent.task_revision)),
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
                insert_task(&tx, &task, commit)?;
                authority.record_admission(&tx, commit)?;
                self.intent_log(&tx, commit)?;
                tx.commit()?;
                authority.materialized();
                Ok(Some(intent.clone()))
            },
            storage_failure,
        )
    }

    /// Called once before releasing the recovered subject. Invalidates only
    /// dispatch authority; old callbacks can still enter EvidenceIngress.
    ///
    /// Obligation validation authenticates a CAS decision object for every
    /// committed step whose decision is not known to hold no obligation. The
    /// first such read may take minutes on a cold disk, so it runs
    /// on a read snapshot before the writer reservation and installation
    /// permit are acquired, streaming each object straight from CAS: no
    /// object bytes are cached and nothing is read under the permit. The
    /// final transaction re-reads only SQL rows to prove the validated
    /// snapshot is still current, then writes. A snapshot invalidated during
    /// validation replans at the top of the loop, with the previous
    /// authority (permit and provider guard) already dropped.
    pub fn start_subject_dispatcher(&self) -> Result<()> {
        loop {
            let plan = self.subject_dispatcher_plan()?;
            let authority = self.reserve_authority()?;
            let applied = authority.with_mutation(&self.ledger, || -> Result<bool> {
                let mut c = self.ledger.conn.lock();
                let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
                authority.check(&tx, self.capabilities.incarnation, None)?;
                if !dispatcher_recovery_unchanged(&plan.rows, &self.obligation_recovery_rows(&tx)?) {
                    // Another writer committed during the read-only validation.
                    // Roll back and plan again against the new durable state.
                    return Ok(false);
                }
                if !plan.old_steps.is_empty() {
                    for (step, head, decoded) in &plan.old_steps {
                        if let Some(decision) = decoded {
                            let commit = step.commit_ref.context("historical committed step has no commit")?;
                            self.enqueue_subject_intents(&tx, head, step, decision, commit, true)?;
                        } else {
                            // Raw decision/receipt references remain rooted in the step.
                            tx.execute("INSERT INTO subject_intent_steps VALUES(?1,'blocked: unreadable historical decision; preserve source and install migrator')",[step.step_id.to_string()])?;
                        }
                    }
                }
                let seq = self.ledger.allocate_seq(&tx)?;
                tx.execute("INSERT INTO subject_dispatch_owner VALUES(1,?1) ON CONFLICT(singleton) DO UPDATE SET owner=excluded.owner",[self.capabilities.incarnation.to_string()])?;
                // Publication T1 commits the claim WITH its armed operation and
                // attempt, so `claimed` now implies an armed send: it becomes
                // UNKNOWN until its existing E1 proves otherwise, and a crash never
                // implies "not sent". A claimed row without an operation is a
                // legacy record of the old split admission (claim committed, arm
                // not): no attempt ever existed, so re-admitting it is safe.
                // A dialogue claim is not dispatcher ownership: it records that
                // the message reached a live endpoint's own durable inbox. The
                // endpoint releases it, so a restart must not re-admit the same
                // created message as an undelivered intent.
                tx.execute("UPDATE subject_intents SET state=CASE WHEN EXISTS(SELECT 1 FROM operations o WHERE o.operation_id=subject_intents.intent_id) THEN 'unknown' ELSE 'ready' END, owner=NULL,revision=revision+1,updated_seq=?1 WHERE state='claimed' AND NOT (kind='dialogue' AND contract=?2)",params![seq.0 as i64, crate::child::CHILD_DIALOGUE_CONTRACT])?;
                self.intent_log(&tx,CommitRef::new(self.ledger.ledger_id(),seq))?;
                // In this transaction: a start that took ownership can not fail afterwards.
                crate::obligation_free_decisions::record(&tx, &plan.free)?;
                tx.commit()?;
                Ok(true)
            }, storage_failure)?;
            if applied { return Ok(()); }
        }
    }

    fn subject_dispatcher_plan(&self) -> Result<SubjectDispatcherPlan> {
        let (rows, raw_steps) = match self.read_dispatcher_snapshot()? {
            Some(snapshot) => snapshot,
            None => {
                let conn = self.ledger.conn.lock();
                let rows = self.obligation_recovery_rows(&conn)?;
                let raw_steps = self.subject_dispatcher_old_steps(&conn)?;
                (rows, raw_steps)
            }
        };
        let mut old_steps = Vec::with_capacity(raw_steps.len());
        for (step, head) in raw_steps {
            let step: SubjectStep = serde_json::from_str(&step)?;
            let head: SubjectBranchHead = serde_json::from_str(&head)?;
            let decoded = step.decision_ref.as_ref()
                .and_then(|o| self.cas.read_object(&o.digest).ok())
                .and_then(|bytes| serde_json::from_slice::<StepDecision>(&bytes).ok())
                .filter(|d| d.schema_version == 3);
            old_steps.push((step, head, decoded));
        }
        let known = self.obligation_free_decisions()?;
        let free = if old_steps.is_empty() {
            // Nothing is written before validation, so validate the snapshot
            // now; no object bytes survive into the write transaction.
            self.validate_obligations(&rows, &known)?
        } else {
            // Historical steps are materialized by the write transaction,
            // but their validation must not read CAS under the installation
            // permit: project them into a throwaway transaction, read the
            // resulting rows and roll back, then validate those rows with
            // streaming CAS reads. The real transaction applies the same
            // calls to the same state, and the snapshot check above proves
            // that state is still current at write time.
            let projected = self.project_dispatcher_old_steps(&old_steps)?;
            self.validate_obligations(&projected, &known)?
        };
        Ok(SubjectDispatcherPlan { rows, old_steps, free })
    }

    /// Materializes the historical dispatcher steps in a throwaway writer
    /// transaction and returns the resulting recovery rows, so validation
    /// sees exactly the rows the real transaction will write without holding
    /// the installation permit across any CAS read.
    fn project_dispatcher_old_steps(
        &self,
        old_steps: &[(SubjectStep, SubjectBranchHead, Option<StepDecision>)],
    ) -> Result<Vec<crate::cognition_archive::CognitionRow>> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction()?;
        for (step, head, decoded) in old_steps {
            if let Some(decision) = decoded {
                let commit = step.commit_ref.context("historical committed step has no commit")?;
                self.enqueue_subject_intents(&tx, head, step, decision, commit, true)?;
            } else {
                tx.execute("INSERT INTO subject_intent_steps VALUES(?1,'blocked: unreadable historical decision; preserve source and install migrator')",[step.step_id.to_string()])?;
            }
        }
        let rows = self.obligation_recovery_rows(&tx)?;
        tx.rollback()?;
        Ok(rows)
    }

    fn read_dispatcher_snapshot(&self) -> Result<Option<DispatcherSnapshot>> {
        let path = self.db_path.as_os_str();
        if !self.capabilities.wal_mode || path.is_empty() || path == ":memory:" {
            return Ok(None);
        }
        let mut reader = match self.open_reader() {
            Ok(reader) => reader,
            Err(error) => {
                tracing::warn!(%error, "no separate dispatcher read connection; validation shares the writer connection");
                return Ok(None);
            }
        };
        let tx = reader.transaction()?;
        let rows = self.obligation_recovery_rows(&tx)?;
        let raw_steps = self.subject_dispatcher_old_steps(&tx)?;
        tx.commit()?;
        Ok(Some((rows, raw_steps)))
    }

    fn subject_dispatcher_old_steps(
        &self,
        conn: &rusqlite::Connection,
    ) -> Result<Vec<(String, String)>> {
        let mut q = conn.prepare("SELECT s.data,h.data FROM subject_steps s JOIN subject_branch_heads h ON s.branch_id=h.branch_id LEFT JOIN subject_intent_steps i ON i.step_id=s.step_id WHERE s.state='committed' AND i.step_id IS NULL ORDER BY s.updated_commit_seq")?;
        Ok(q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The intents this subject asked for whose capability is not installed.
    ///
    /// An unbound intent is not a refusal: the subject asked for something
    /// this installation cannot serve yet. The list is what makes the gap
    /// visible to it — the subject can install the capability or carry the
    /// intent forward (G57).
    ///
    /// Only intents this installation **never dispatched** belong here:
    /// `state='blocked'` with no dispatch evidence. Rows carrying
    /// `dispatch_attempted=1` are excluded, because "nothing was executed,
    /// external impact unknown" would be false for them; they are projected by
    /// [`Self::attempted_but_blocked_subject_intents`] together with the reason
    /// the dispatcher observed (#248).
    ///
    /// Rows written before dispatch evidence existed default to `0`, so they
    /// keep the historical projection rather than silently disappearing.
    pub fn unbound_subject_intents(
        &self,
        agent_id: EntityId,
        limit: usize,
    ) -> Result<Vec<CommittedIntent>> {
        let limit = i64::try_from(limit)
            .map_err(|_| anyhow::anyhow!("unbound intent limit is too large"))?;
        let c = self.ledger.conn.lock();
        let mut q = c.prepare("SELECT intent_id,step_id,kind,contract,payload,state,owner,revision,result_ref FROM subject_intents WHERE agent_id=?1 AND state='blocked' AND dispatch_attempted=0 AND kind IN ('dialogue','policy','memory') AND contract NOT IN (?2,?3,?4) ORDER BY created_seq,intent_id LIMIT ?5")?;
        let rows = q
            .query_map(params![agent_id.to_string(),
                crate::semantic_wait::SEMANTIC_WAIT_CONTRACT,
                crate::child::CHILD_DIALOGUE_CONTRACT,
                crate::subject_state::OBLIGATION_TERMINAL_CONTRACT,
                limit], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, u64>(7)?,
                    r.get::<_, Option<String>>(8)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(
                |(id, step, kind, contract, payload, state, owner, revision, result_ref)| {
                    decode_committed_intent(
                        id, step, kind, contract, payload, state, owner, revision, result_ref,
                    )
                },
            )
            .collect()
    }

    /// Blocked intents on `branch` carrying the requested dispatch evidence
    /// classification, ordered newest-first so older failures or other branches
    /// cannot crowd out current branch receipts (#248).
    pub fn blocked_subject_intents_for_branch(
        &self,
        agent_id: EntityId,
        branch: &shenko_types::ids::BranchId,
        evidence: IntentDispatchEvidence,
        limit: usize,
    ) -> Result<Vec<CommittedIntent>> {
        let limit = i64::try_from(limit)
            .map_err(|_| anyhow::anyhow!("blocked intent limit is too large"))?;
        let c = self.ledger.conn.lock();
        let mut q = c.prepare(
            "SELECT i.intent_id,i.step_id,i.kind,i.contract,i.payload,i.state,i.owner,i.revision,i.result_ref
             FROM subject_intents i
             JOIN subject_steps s ON s.step_id=i.step_id
             WHERE i.agent_id=?1 AND s.branch_id=?2 AND i.state='blocked'
               AND i.dispatch_attempted=?3 AND i.kind IN ('dialogue','policy','memory')
             ORDER BY i.updated_seq DESC, i.created_seq DESC, i.intent_id DESC
             LIMIT ?4",
        )?;
        let rows = q
            .query_map(
                params![
                    agent_id.to_string(),
                    branch.0.to_string(),
                    evidence.as_sql_i64(),
                    limit
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, u64>(7)?,
                        r.get::<_, Option<String>>(8)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(
                |(id, step, kind, contract, payload, state, owner, revision, result_ref)| {
                    decode_committed_intent(
                        id, step, kind, contract, payload, state, owner, revision, result_ref,
                    )
                },
            )
            .collect()
    }

    /// Intents on `branch` this installation really dispatched and that did not
    /// take effect, ordered newest-first.
    pub fn attempted_but_blocked_subject_intents(
        &self,
        agent_id: EntityId,
        branch: &shenko_types::ids::BranchId,
        limit: usize,
    ) -> Result<Vec<CommittedIntent>> {
        self.blocked_subject_intents_for_branch(
            agent_id,
            branch,
            IntentDispatchEvidence::DispatchedRefused,
            limit,
        )
    }

    /// Intents on `branch` whose installed dispatcher rejected invalid arguments
    /// or a stale target revision before applying any external mutation.
    pub fn pre_dispatch_refused_subject_intents(
        &self,
        agent_id: EntityId,
        branch: &shenko_types::ids::BranchId,
        limit: usize,
    ) -> Result<Vec<CommittedIntent>> {
        self.blocked_subject_intents_for_branch(
            agent_id,
            branch,
            IntentDispatchEvidence::PreDispatchRefused,
            limit,
        )
    }

    pub fn settled_resource_policy_receipts(&self, branch: &shenko_types::ids::BranchId, limit: u32)
        -> Result<Vec<(String, Option<String>)>> {
        let conn = self.ledger.conn.lock();
        let mut query = conn.prepare_cached("SELECT i.intent_id,i.result_ref FROM subject_intents i
            JOIN subject_steps s ON s.step_id=i.step_id
            WHERE s.branch_id=?1 AND i.kind='policy' AND i.state='settled' AND i.contract=?2
            ORDER BY i.created_seq DESC,i.intent_id LIMIT ?3")?;
        let rows = query.query_map(params![branch.0.to_string(), RESOURCE_SHARE_CONTRACT, limit],
            |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 在分页之前限定分支及终态回执的展示范围，避免旧回执挤掉新请求。
    pub fn projected_task_cancellations(&self, head: &shenko_types::subject::SubjectBranchHead, limit: u32)
        -> Result<Vec<(String, String, Option<String>)>>
    {
        let conn = self.ledger.conn.lock();
        let mut query = conn.prepare_cached("SELECT i.intent_id,i.state,i.result_ref FROM subject_intents i
            JOIN subject_steps s ON s.step_id=i.step_id
            WHERE s.branch_id=?1 AND i.kind='task_cancel' AND (i.state!='settled' OR i.step_id=?2)
            ORDER BY i.created_seq DESC,i.intent_id LIMIT ?3")?;
        let rows = query.query_map(params![head.branch_id.0.to_string(), head.committed_step_id.map(|id| id.to_string()), limit],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn committed_intents(
        &self,
        kind: Option<&str>,
        state: Option<&str>,
        limit: usize,
    ) -> Result<Vec<CommittedIntent>> {
        let c = self.ledger.conn.lock();
        let mut q=c.prepare("SELECT intent_id,step_id,kind,contract,payload,state,owner,revision,result_ref FROM subject_intents WHERE (?1 IS NULL OR kind=?1) AND (?2 IS NULL OR state=?2) ORDER BY created_seq,intent_id LIMIT ?3")?;
        let rows = q
            .query_map(params![kind, state, limit as i64], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, u64>(7)?,
                    r.get::<_, Option<String>>(8)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(
                |(id, step, kind, contract, payload, state, owner, revision, result_ref)| {
                    decode_committed_intent(
                        id, step, kind, contract, payload, state, owner, revision, result_ref,
                    )
                },
            )
            .collect()
    }

    /// Read one intent by identity.
    ///
    /// `committed_intents` pages by creation order, so it cannot answer "what
    /// happened to THIS intent" for a ledger larger than one page. A consumer
    /// that just observed a dispatch refusal (for example `arm_publication`
    /// answering `None`) needs exactly one identity's committed `state` and
    /// `result_ref`.
    pub fn committed_intent(&self, intent_id: EntityId) -> Result<Option<CommittedIntent>> {
        let conn = self.ledger.conn.lock();
        let row: Option<(String, String, String, String, String, String, Option<String>, u64, Option<String>)> =
            conn.query_row(
                "SELECT intent_id,step_id,kind,contract,payload,state,owner,revision,result_ref FROM subject_intents WHERE intent_id=?1",
                [intent_id.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                    ))
                },
            )
            .optional()?;
        row.map(
            |(id, step, kind, contract, payload, state, owner, revision, result_ref)| {
                decode_committed_intent(
                    id, step, kind, contract, payload, state, owner, revision, result_ref,
                )
            },
        )
        .transpose()
    }

    /// Settle one dispatched resource-share intent with the broker receipt or
    /// an honest blocked reason. The ready/revision predicate prevents a late
    /// worker from overwriting a newer settlement.
    ///
    /// `dispatch_attempted` records whether an external effect was really
    /// attempted; it separates "never executed, impact unknown" from
    /// "dispatched and refused" in the subject projection (issue #248).
    pub fn settle_resource_policy_intent(
        &self,
        intent_id: EntityId,
        expected_revision: u64,
        state: &str,
        result_ref: &str,
        dispatch_evidence: IntentDispatchEvidence,
    ) -> anyhow::Result<()> {
        if !matches!(state, "settled" | "blocked") {
            return Err(ShenkoError::conflict(
                "resource policy intent state must be settled or blocked",
            )
            .into());
        }
        let authority = self.reserve_authority()?;
        authority.with_mutation(
            &self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                authority.check(&tx, self.capabilities.incarnation, None)?;
                self.check_dispatch_owner(&tx)?;
                let seq = self.ledger.allocate_seq(&tx)?;
                let updated = tx.execute(
                    "UPDATE subject_intents SET state=?2,owner=NULL,revision=revision+1,updated_seq=?3,result_ref=?4,dispatch_attempted=?7 \
                     WHERE intent_id=?1 AND kind='policy' AND contract=?5 AND state='ready' AND revision=?6",
                    params![
                        intent_id.to_string(),
                        state,
                        seq.0 as i64,
                        result_ref,
                        RESOURCE_SHARE_CONTRACT,
                        expected_revision,
                        dispatch_evidence.as_sql_i64()
                    ],
                )?;
                if updated != 1 {
                    return Err(ShenkoError::conflict("stale resource policy intent").into());
                }
                self.intent_log(&tx, CommitRef::new(self.ledger.ledger_id(), seq))?;
                tx.commit()?;
                Ok(())
            },
            storage_failure,
        )
    }

    pub fn settle_task_cancel_intent(
        &self,
        intent_id: EntityId,
        expected_revision: u64,
        state: &str,
        result_ref: &str,
    ) -> anyhow::Result<()> {
        if !matches!(state, "settled" | "blocked") {
            return Err(ShenkoError::conflict(
                "task cancel intent state must be settled or blocked",
            )
            .into());
        }
        let authority = self.reserve_authority()?;
        authority.with_mutation(
            &self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                authority.check(&tx, self.capabilities.incarnation, None)?;
                self.check_dispatch_owner(&tx)?;
                let seq = self.ledger.allocate_seq(&tx)?;
                let updated = tx.execute(
                    "UPDATE subject_intents SET state=?2,owner=NULL,revision=revision+1,updated_seq=?3,result_ref=?4 \
                     WHERE intent_id=?1 AND kind='task_cancel' AND contract=?5 AND state='ready' AND revision=?6",
                    params![
                        intent_id.to_string(),
                        state,
                        seq.0 as i64,
                        result_ref,
                        TASK_CANCEL_CONTRACT,
                        expected_revision
                    ],
                )?;
                if updated != 1 {
                    return Err(ShenkoError::conflict("stale task cancel intent").into());
                }
                self.intent_log(&tx, CommitRef::new(self.ledger.ledger_id(), seq))?;
                tx.commit()?;
                Ok(())
            },
            storage_failure,
        )
    }

    /// Deterministic memory worker: same DB transaction as its progress/result.
    /// No model, network or filesystem worker runs under this mutation line.
    ///
    /// One unusable intent does not wedge the batch: an intent this settler
    /// cannot honour is isolated with a visible outcome and the remaining
    /// intents still settle. The count is what this pass really settled.
    pub fn settle_subject_memory(&self) -> Result<usize> {
        // The dispatcher runs this four times a second, and this pass is also
        // its fence: a changed authority or dispatch owner must fail it even
        // when nothing is queued. An idle pass keeps those checks but reads
        // them without the writer transaction; the transaction below re-reads
        // under the same reservation.
        let authority = self.reserve_authority()?;
        authority.with_mutation(&self.ledger, || {
            let mut c = self.ledger.conn.lock();
            {
                authority.check(&c, self.capabilities.incarnation, None)?;
                self.check_dispatch_owner(&c)?;
                let ready: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM subject_intents WHERE state='ready' AND kind='memory')",
                    [], |row| row.get(0))?;
                if !ready { return Ok(0); }
            }
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            authority.check(&tx, self.capabilities.incarnation, None)?;
            self.check_dispatch_owner(&tx)?;
            // Select the subject queue itself: an inner join would silently
            // abandon a ready request whose memory row is missing.
            let rows = {
                let mut q = tx.prepare(
                    "SELECT intent_id,payload,revision,agent_id,contract FROM subject_intents
                     WHERE kind='memory' AND state='ready' ORDER BY created_seq,intent_id LIMIT 32",
                )?;
                q.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
                    row.get::<_, u64>(2)?, row.get::<_, String>(3)?, row.get::<_, String>(4)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            if rows.is_empty() { return Ok(0); }
            let seq = self.ledger.allocate_seq(&tx)?;
            let mut settled = 0usize;
            for (id, payload, revision, agent, contract) in rows {
                let id: EntityId = id.parse()?;
                let entry = match subject_memory_entry(&tx, id, &agent, &contract, &payload) {
                    Ok(entry) => entry,
                    Err(ShenkoError::Conflict(reason) | ShenkoError::NotFound(reason)) => {
                        self.isolate_subject_memory_intent(&tx, id, revision, seq, &reason)?;
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                // The dedicated subject binding was checked above, including
                // the sealed bytes. It intentionally has no library sidecar.
                if let Err(error) = Store::write_memory_entry(&tx, &entry, Some(id), seq) {
                    match error {
                        ShenkoError::Conflict(reason) | ShenkoError::NotFound(reason) => {
                            self.isolate_subject_memory_intent(&tx, id, revision, seq, &reason)?;
                            continue;
                        }
                        other => return Err(other.into()),
                    }
                }
                ensure!(tx.execute(
                    "UPDATE subject_intents SET state='settled',owner=?2,revision=revision+1,updated_seq=?3,result_ref=?4
                     WHERE intent_id=?1 AND state='ready' AND revision=?5",
                    params![id.to_string(), self.capabilities.incarnation.to_string(), seq.0 as i64,
                        format!("memory:{}", entry.entry_id), revision],
                )? == 1, "stale_intent");
                self.append_intent_result_fact(&tx, id, entry.entry_id, &serde_json::json!({
                    "kind": "memory_receipt", "entry_id": entry.entry_id,
                    "commit_ref": CommitRef::new(self.ledger.ledger_id(), seq),
                    "outcome": "committed",
                }))?;
                settled += 1;
            }
            self.intent_log(&tx, CommitRef::new(self.ledger.ledger_id(), seq))?;
            tx.commit()?;
            Ok(settled)
        }, storage_failure)
    }

    /// Isolate one subject memory intent this settler cannot honour.
    ///
    /// The intent keeps a visible, honest outcome instead of being retried
    /// forever: it is blocked with the reason (the subject may carry the
    /// intent forward), and its library-side row is failed with the same
    /// reason, so no request stays `accepted` with no entry, no failure and
    /// no owner.
    fn isolate_subject_memory_intent(
        &self,
        tx: &Transaction<'_>,
        intent_id: EntityId,
        revision: u64,
        seq: shenko_types::ids::LedgerSeq,
        reason: &str,
    ) -> Result<()> {
        ensure!(tx.execute(
            "UPDATE subject_intents SET state='blocked',owner=NULL,revision=revision+1,updated_seq=?2,result_ref=?3
             WHERE intent_id=?1 AND state='ready' AND revision=?4",
            params![intent_id.to_string(), seq.0 as i64, reason, revision],
        )? == 1, "stale_intent");
        tx.execute(
            "UPDATE memory_intents SET state='failed',reason=?2,updated_at_ms=?3
             WHERE intent_id=?1 AND state='accepted'",
            params![intent_id.to_string(), reason, chrono::Utc::now().timestamp_millis()],
        )?;
        self.append_intent_result_fact(tx, intent_id, EntityId::new(), &serde_json::json!({
            "kind": "memory_receipt", "entry_id": null,
            "commit_ref": CommitRef::new(self.ledger.ledger_id(), seq),
            "outcome": "failed", "reason": reason,
        }))?;
        Ok(())
    }

    pub fn subject_publication(&self, id: EntityId) -> Result<PublicationIntent> {
        let c = self.ledger.conn.lock();
        let payload: String = c.query_row(
            "SELECT payload FROM subject_intents WHERE intent_id=?1 AND kind='publication'",
            [id.to_string()],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&payload)?)
    }

    pub(crate) fn check_dispatch_owner(&self, tx: &rusqlite::Connection) -> Result<()> {
        let owner: String = tx.query_row(
            "SELECT owner FROM subject_dispatch_owner WHERE singleton=1",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            owner == self.capabilities.incarnation.to_string(),
            "stale_subject_dispatcher"
        );
        Ok(())
    }

    pub fn committed_decisions_after(
        &self,
        agent_id: EntityId,
        seq: u64,
        after_step_id: Option<EntityId>,
        limit: usize,
    ) -> Result<Vec<(u64, SubjectStep, StepDecision)>> {
        let rows = {
            let c = self.ledger.conn.lock();
            let head_branch: Option<String> = c
                .query_row(
                    "SELECT branch_id FROM subject_branch_heads WHERE agent_id=?1",
                    [agent_id.to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(head_branch) = head_branch else {
                return Ok(Vec::new());
            };
            let head_branch: EntityId = head_branch.parse()?;
            let lineage = crate::subject_branches::branch_lineage(&c, head_branch)?;
            let mut candidates: Vec<(u64, u64, String, String)> = Vec::new();
            let mut after_key: Option<(u64, u64, String)> = None;
            let after_str = after_step_id.map(|id| id.to_string());
            // Rows at the cursor's own sequence are ordered by the step number
            // across branches, so all of them are read; later rows need no
            // more than one page per segment.
            for segment in &lineage {
                let bound = segment.max_step_no.map_or(Ok(i64::MAX), i64::try_from)?;
                for (range, count) in [
                    ("updated_commit_seq=?2", if after_str.is_some() { i64::MAX } else { 0 }),
                    ("updated_commit_seq>?2", i64::try_from(limit)?),
                ] {
                    let mut q = c.prepare_cached(&format!(
                        "SELECT updated_commit_seq, step_no, step_id, data
                         FROM subject_steps
                         WHERE branch_id=?1 AND state='committed' AND {range} AND step_no<=?3
                         ORDER BY updated_commit_seq, step_no, step_id LIMIT ?4"))?;
                    let step_rows = q
                        .query_map(rusqlite::params![segment.branch_id.to_string(), i64::try_from(seq)?, bound, count], |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                            ))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    for (replay_seq, step_no, step_id, data) in step_rows {
                        let replay_seq = u64::try_from(replay_seq)?;
                        let cumulative_step_no = segment.cumulative_step_offset.saturating_add(u64::try_from(step_no)?);
                        if after_str.as_deref() == Some(step_id.as_str()) {
                            after_key = Some((replay_seq, cumulative_step_no, step_id.clone()));
                        }
                        candidates.push((replay_seq, cumulative_step_no, step_id, data));
                    }
                }
            }
            candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
            candidates
                .into_iter()
                .filter(|(replay_seq, cumulative_step_no, step_id, _)| {
                    if *replay_seq > seq {
                        true
                    } else if *replay_seq == seq {
                        match &after_key {
                            Some((_, after_cum, after_id)) => {
                                (*cumulative_step_no, step_id.as_str()) > (*after_cum, after_id.as_str())
                            }
                            None => false,
                        }
                    } else {
                        false
                    }
                })
                .take(limit)
                .collect::<Vec<_>>()
        };
        rows.into_iter()
            .map(|(replay_seq, cumulative_step_no, _, data)| self.committed_decision(replay_seq, cumulative_step_no, &data))
            .collect()
    }

    fn committed_decision(&self, replay_seq: u64, step_no: u64, data: &str) -> Result<(u64, SubjectStep, StepDecision)> {
        let mut step: SubjectStep = serde_json::from_str(data)?;
        // Project monotonic step number across branch forks without
        // altering the immutable persisted row on disk.
        step.step_no = step_no;
        let object = step
            .decision_ref
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("committed step missing decision"))?;
        let bytes = self.cas.read_object(&object.digest)?;
        ensure!(
            bytes.len() as u64 == object.bytes && Digest::blake3(&bytes) == object.digest,
            "decision_object_corruption"
        );
        let decision = serde_json::from_slice(&bytes)?;
        Ok((replay_seq, step, decision))
    }

    /// Positions of the newest committed steps on the subject's current
    /// lineage, newest first, in the reverse of the replay order. `before`
    /// leaves out that position and everything after it.
    pub fn committed_positions_before(&self, agent_id: EntityId, before: Option<CommittedPosition>, limit: usize)
        -> Result<Vec<CommittedPosition>> {
        let conn = self.ledger.conn.lock();
        let head: Option<String> = conn.query_row("SELECT branch_id FROM subject_branch_heads WHERE agent_id=?1",
            [agent_id.to_string()], |row| row.get(0)).optional()?;
        let Some(head) = head else { return Ok(Vec::new()) };
        let (last_seq, last_step) = match before {
            Some(at) => (i64::try_from(at.seq)?, at.step_no),
            None => (i64::MAX, 0),
        };
        let mut found = Vec::new();
        for segment in crate::subject_branches::branch_lineage(&conn, head.parse()?)? {
            let bound = segment.max_step_no.map_or(Ok(i64::MAX), i64::try_from)?;
            let offset = segment.cumulative_step_offset;
            // Several steps can share one sequence after an import. The step
            // number orders them, so the cursor compares both.
            let mut query = conn.prepare_cached(
                "SELECT updated_commit_seq,step_no,step_id FROM subject_steps INDEXED BY idx_subject_steps_branch_commit
                 WHERE branch_id=?1 AND state='committed' AND step_no<=?3
                   AND (updated_commit_seq,step_no)<(?2,?4)
                 ORDER BY updated_commit_seq DESC,step_no DESC,step_id DESC LIMIT ?5")?;
            let own_step = i64::try_from(last_step.saturating_sub(offset))?;
            let rows = query.query_map(params![segment.branch_id.to_string(), last_seq, bound, own_step, i64::try_from(limit)?],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (seq, step_no, step_id) in rows {
                found.push(CommittedPosition { seq: u64::try_from(seq)?,
                    step_no: offset.saturating_add(u64::try_from(step_no)?), step_id: step_id.parse()? });
            }
        }
        found.sort_by_key(|at| std::cmp::Reverse((at.seq, at.step_no)));
        found.truncate(limit);
        Ok(found)
    }

    /// The decision committed at one position that `committed_positions_before` returned.
    pub fn committed_decision_at(&self, at: CommittedPosition) -> Result<(u64, SubjectStep, StepDecision)> {
        let data: String = self.ledger.conn.lock().query_row(
            "SELECT data FROM subject_steps WHERE step_id=?1 AND state='committed'", [at.step_id.to_string()], |row| row.get(0))?;
        self.committed_decision(at.seq, at.step_no, &data)
    }

    pub(crate) fn intent_log(&self, tx: &Transaction<'_>, commit: CommitRef) -> Result<()> {
        tx.execute(
            "INSERT INTO commit_log(ledger_id,seq,incarnation,entity_count) VALUES(?1,?2,?3,1)",
            params![
                commit.ledger_id.to_string(),
                commit.seq.0 as i64,
                self.capabilities.incarnation.to_string()
            ],
        )?;
        Ok(())
    }
}

/// One `subject_intents` row as the reader sees it.
#[allow(clippy::too_many_arguments)]
fn decode_committed_intent(
    intent_id: String,
    step_id: String,
    kind: String,
    contract: String,
    payload: String,
    state: String,
    owner: Option<String>,
    revision: u64,
    result_ref: Option<String>,
) -> Result<CommittedIntent> {
    Ok(CommittedIntent {
        intent_id: intent_id.parse()?,
        step_id: step_id.parse()?,
        kind,
        contract,
        payload: serde_json::from_str(&payload)?,
        state,
        owner,
        revision,
        result_ref,
    })
}

pub(crate) fn insert_task(
    tx: &Transaction<'_>,
    task: &TaskRecord,
    commit: CommitRef,
) -> Result<(), shenko_types::error::ShenkoError> {
    tx.execute(
        "INSERT INTO tasks(task_id,record_revision,data,updated_commit_seq,title) VALUES(?1,?2,?3,?4,?5)",
        params![
            task.task_id.to_string(),
            task.record_revision.0 as i64,
            serde_json::to_string(task)?,
            commit.seq.0 as i64,
            task.title(),
        ],
    )
    .map_err(|e| shenko_types::error::ShenkoError::storage(e.to_string()))?;
    Ok(())
}
fn storage_failure(e: &anyhow::Error) -> bool {
    e.is::<rusqlite::Error>()
        || e.is::<serde_json::Error>()
        || e.downcast_ref::<shenko_types::error::ShenkoError>()
            .is_some_and(|e| matches!(e, shenko_types::error::ShenkoError::Storage(_)))
}

/// The outcome of delivering one authored dialogue message to its endpoint.
enum DialogueOutcome {
    /// The message is in the endpoint's inbox, bound to that endpoint's own
    /// identity at delivery time.
    Delivered {
        target_task_id: EntityId,
        target_revision: u64,
    },
    /// The endpoint is gone, finished or was cancelled. The message stays a
    /// durable fact with an honest outcome; it is never delivered to a newer
    /// authority.
    Late(String),
}

/// Deliver one authored dialogue message to the endpoint it addresses.
///
/// The delivery is bound to the endpoint's exact identity: its task id, its
/// current record revision, the invocation it runs under and the authority
/// it runs with. The message is placed in the endpoint's durable inbox and a
/// parked endpoint becomes eligible again: the message is the event the
/// endpoint was waiting for.
fn deliver_child_dialogue(
    tx: &Transaction<'_>,
    head: &SubjectBranchHead,
    step: &SubjectStep,
    intent: &DialogueIntent,
    commit: CommitRef,
) -> Result<DialogueOutcome, shenko_types::error::ShenkoError> {
    use crate::child::{DIALOGUE_INBOX, DialogueDelivery, read_task, write_task};
    use shenko_types::error::ShenkoError;
    // The direction of a message is part of its meaning, not decoration. The
    // subject loop authors turns that address a child; a `to_subject` intent
    // is the child's own answer to its parent and is never delivered into a
    // child's inbox as if the child had written to itself.
    if intent.direction != shenko_types::subject::DialogueDirection::ToChild {
        return Ok(DialogueOutcome::Late(
            "a to_subject dialogue turn is authored by a child endpoint, not by the subject loop; it was not delivered"
                .into(),
        ));
    }
    let Some(mut target) = read_task(tx, intent.target_task_id)
        .map_err(crate::store::storage_error)? else {
        return Ok(DialogueOutcome::Late(
            "the dialogue endpoint does not exist".into(),
        ));
    };
    if target.agent_id != head.agent_id {
        return Ok(DialogueOutcome::Late(
            "the dialogue endpoint belongs to another subject".into(),
        ));
    }
    if !crate::child::task_in_current_branch(tx, &target, head).map_err(crate::store::storage_error)? {
        return Ok(DialogueOutcome::Late("the dialogue endpoint belongs to a retained parent branch".into()));
    }
    if target.abort_request.is_some() {
        return Ok(DialogueOutcome::Late(
            "the dialogue endpoint was cancelled".into(),
        ));
    }
    if target.is_terminal() {
        return Ok(DialogueOutcome::Late(
            "the dialogue endpoint already finished; the message was not delivered to a live endpoint"
                .into(),
        ));
    }
    let mut inbox: Vec<DialogueDelivery> = match target.memos.remove(DIALOGUE_INBOX) {
        Some(value) => serde_json::from_value(value)?,
        None => Vec::new(),
    };
    if inbox
        .iter()
        .any(|delivery| delivery.intent_id == intent.intent_id)
    {
        // The same identity is never a second delivery.
        return Ok(DialogueOutcome::Delivered {
            target_task_id: target.task_id,
            target_revision: target.record_revision.0,
        });
    }
    inbox.push(DialogueDelivery {
        intent_id: intent.intent_id,
        target_task_id: target.task_id,
        message: intent.message.clone(),
        in_reply_to: intent.in_reply_to,
        sender_step_id: step.step_id,
        target_revision: target.record_revision.0,
        target_invocation_id: match &target.state {
            TaskState::Running { invocation_id, .. } => Some(*invocation_id),
            _ => None,
        },
        authority_delegation_id: Some(match &target.owner {
            TaskOwner::Task { id } => *id,
            TaskOwner::Conversation { id } => *id,
        }),
        delivered_at: chrono::Utc::now(),
        // A subject turn: the sender is the step, not a peer.
        sender_task_id: None,
        sender_name: None,
    });
    target
        .memos
        .insert(DIALOGUE_INBOX.into(), serde_json::to_value(&inbox)?);
    // A parked endpoint becomes eligible again: the message is the event it
    // was waiting for.
    if matches!(target.dispatch_eligibility, DispatchEligibility::Parked { .. }) {
        target.dispatch_eligibility = DispatchEligibility::Ready;
    }
    target.record_revision = target.record_revision.next();
    target.updated_commit = commit;
    write_task(tx, &target).map_err(crate::store::storage_error)?;
    Ok(DialogueOutcome::Delivered {
        target_task_id: target.task_id,
        target_revision: target.record_revision.0,
    })
}
