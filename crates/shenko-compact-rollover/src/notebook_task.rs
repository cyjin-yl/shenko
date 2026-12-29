//! The installed notebook definition — `context.notebook`.
//!
//! One native definition, four operations, all branch-scoped to the caller's
//! own subject:
//!
//! * `read` — the newest journaled revision and the visible notebook;
//! * `replace` — append a new note revision, compare-and-append on the
//!   revision the caller read, then request a rollover at the next safe
//!   boundary so the next prompt carries the saved working state;
//! * `clear` — end the visible notebook with a clearing revision (a reset),
//!   then request the same rollover;
//! * `rollover` — request a new window at the next safe boundary without
//!   changing the notebook.
//!
//! The definition is installed by the notes-rollover policy unit, so
//! disabling or uninstalling that unit withdraws it. Nothing here calls a
//! model, and no operation rewrites the raw history.
use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use shenko_context_policy::{
    MAX_NOTE_BYTES, NoteRevision, NoteSource, NotesError, NotesJournal, PolicyRegistry,
    RolloverRequest, merge_note_append, merge_note_remove_section, merge_note_upsert_section,
    normalize_section_title,
};
use shenko_store::Store;
use shenko_kernel::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation, task::ShellCommand};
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

const CONTRACT: &[u8] = b"shenko.context.notebook/v1: branch-journaled working notes and safe-boundary rollover requests; no summarization model; raw history unchanged";

pub const DEFINITION_KIND: &str = "context.notebook";
pub const DEFINITION_VERSION: u32 = 1;
const OPERATION_NAME: &str = "context.notebook.v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum NotebookOp {
    Read,
    Replace,
    Append,
    UpsertSection,
    RemoveSection,
    Clear,
    Rollover,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct NotebookInput {
    op: NotebookOp,
    /// The revision the caller last read; 0 means "no note yet".
    expected_revision: Option<u64>,
    /// Heading title for `upsert_section` / `remove_section` (without leading `##`).
    section: Option<String>,
    text: Option<String>,
    /// Optional rollover request on non-destructive updates (`append`,
    /// `upsert_section`, `remove_section`; defaults to false so routine note
    /// updates do not force an unnecessary window cut).
    rollover: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum FrozenOp {
    Read { #[serde(default, skip_serializing_if = "Option::is_none")] expected_revision: Option<u64> },
    Replace { expected_revision: u64, text: String },
    Append { expected_revision: u64, text: String, rollover: bool },
    UpsertSection { expected_revision: u64, section: String, text: String, rollover: bool },
    RemoveSection { expected_revision: u64, section: String, rollover: bool },
    Clear { expected_revision: u64 },
    Rollover,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FrozenInput {
    schema_version: u32,
    scope_id: EntityId,
    op: FrozenOp,
}

pub struct ContextNotebookHandler {
    store: Arc<Store>,
    notes: Arc<dyn NotesJournal>,
    registry: Arc<PolicyRegistry>,
}

impl ContextNotebookHandler {
    pub fn new(
        store: Arc<Store>,
        notes: Arc<dyn NotesJournal>,
        registry: Arc<PolicyRegistry>,
    ) -> Self {
        Self { store, notes, registry }
    }

    fn plugin_id() -> EntityId {
        "3f5a2a58-6a54-4c1b-9d55-2b8f0c2f5d31"
            .parse()
            .expect("fixed context notebook plugin UUID")
    }

    fn seal_bytes(&self, bytes: &[u8], schema: &str) -> Result<ObjectRef> {
        match self.store.cas.seal_object(bytes, "application/json", "native-context-notebook", schema, 1) {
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

    fn freeze(&self, value: serde_json::Value, scope_id: EntityId) -> Result<FrozenInput> {
        let NotebookInput { op, expected_revision, section, text, rollover } = serde_json::from_value(value)?;
        let op = match op {
            NotebookOp::Read => {
                ensure!(
                    section.as_deref().is_none_or(str::is_empty)
                        && text.as_deref().is_none_or(str::is_empty)
                        && rollover.is_none_or(|v| !v),
                    "read accepts no section, text or rollover"
                );
                FrozenOp::Read { expected_revision: expected_revision.filter(|r| *r != 0) }
            }
            NotebookOp::Replace => {
                ensure!(section.is_none(), "replace accepts no section; use op=upsert_section for section-level updates");
                let text = text.context("replace requires text")?;
                ensure!(!text.trim().is_empty(), "replace requires non-empty text; use op=clear to end the notebook");
                ensure!(
                    text.len() <= MAX_NOTE_BYTES,
                    "note text of {} UTF-8 bytes exceeds the {MAX_NOTE_BYTES}-byte limit; the previous note is unchanged",
                    text.len()
                );
                FrozenOp::Replace {
                    expected_revision: expected_revision
                        .context("replace requires the expected_revision the caller read (0 when there is none)")?,
                    text,
                }
            }
            NotebookOp::Append => {
                ensure!(section.is_none(), "append accepts no section; use op=upsert_section for named sections");
                let text = text.context("append requires text")?;
                ensure!(!text.trim().is_empty(), "append requires non-empty text");
                ensure!(
                    text.len() <= MAX_NOTE_BYTES,
                    "appended text of {} UTF-8 bytes exceeds the {MAX_NOTE_BYTES}-byte limit; the previous note is unchanged",
                    text.len()
                );
                FrozenOp::Append {
                    expected_revision: expected_revision
                        .context("append requires the expected_revision the caller read (0 when there is none)")?,
                    text,
                    rollover: rollover.unwrap_or(false),
                }
            }
            NotebookOp::UpsertSection => {
                let raw_section = section.context("upsert_section requires section")?;
                let section = normalize_section_title(&raw_section)
                    .context("upsert_section requires a non-empty single-line section title")?;
                let text = text.context("upsert_section requires text")?;
                ensure!(!text.trim().is_empty(), "upsert_section requires non-empty text; use op=remove_section to drop a section");
                ensure!(
                    text.len() <= MAX_NOTE_BYTES,
                    "section text of {} UTF-8 bytes exceeds the {MAX_NOTE_BYTES}-byte limit; the previous note is unchanged",
                    text.len()
                );
                FrozenOp::UpsertSection {
                    expected_revision: expected_revision
                        .context("upsert_section requires the expected_revision the caller read (0 when there is none)")?,
                    section,
                    text,
                    rollover: rollover.unwrap_or(false),
                }
            }
            NotebookOp::RemoveSection => {
                ensure!(text.is_none(), "remove_section accepts no text");
                let raw_section = section.context("remove_section requires section")?;
                let section = normalize_section_title(&raw_section)
                    .context("remove_section requires a non-empty single-line section title")?;
                FrozenOp::RemoveSection {
                    expected_revision: expected_revision
                        .context("remove_section requires the expected_revision the caller read")?,
                    section,
                    rollover: rollover.unwrap_or(false),
                }
            }
            NotebookOp::Clear => {
                ensure!(
                    section.as_deref().is_none_or(str::is_empty)
                        && text.as_deref().is_none_or(str::is_empty),
                    "clear accepts no section or text"
                );
                FrozenOp::Clear {
                    expected_revision: expected_revision
                        .context("clear requires the expected_revision the caller read (0 when there is none)")?,
                }
            }
            NotebookOp::Rollover => {
                ensure!(
                    matches!(expected_revision, None | Some(0))
                        && section.as_deref().is_none_or(str::is_empty)
                        && text.as_deref().is_none_or(str::is_empty)
                        && rollover.is_none_or(|v| !v),
                    "rollover accepts no expected_revision, section, text or rollover"
                );
                FrozenOp::Rollover
            }
        };
        Ok(FrozenInput { schema_version: 1, scope_id, op })
    }

    fn frozen(&self, operation: &OperationRecord) -> Result<FrozenInput> {
        let object = &operation.final_input_ref;
        let bytes = self.store.cas.read_object(&object.digest)?;
        ensure!(
            bytes.len() as u64 == object.bytes
                && Digest::blake3(&bytes) == object.digest
                && operation.input_digest == object.digest,
            "notebook_frozen_input_mismatch"
        );
        let frozen: FrozenInput = serde_json::from_slice(&bytes)?;
        ensure!(frozen.schema_version == 1, "unsupported_notebook_input_schema");
        Ok(frozen)
    }

    fn check_scope(&self, frozen: &FrozenInput) -> Result<()> {
        ensure!(
            self.notes.scope_id() == frozen.scope_id,
            "notebook journal belongs to scope {}, not {}",
            self.notes.scope_id(),
            frozen.scope_id
        );
        ensure!(
            self.registry.ledger().scope_id() == frozen.scope_id,
            "context chain belongs to scope {}, not {}",
            self.registry.ledger().scope_id(),
            frozen.scope_id
        );
        Ok(())
    }

    fn note_view(note: &NoteRevision) -> serde_json::Value {
        serde_json::json!({
            "revision": note.revision,
            "visible": note.visible,
            "text": note.text,
            "source": note.source.label(),
            "written_at_ms": note.written_at_ms,
        })
    }

    fn read(&self, frozen: &FrozenInput) -> Result<(serde_json::Value, OperationOutcome)> {
        self.check_scope(frozen)?;
        // One journal read answers both "what is the head" and "what page did
        // I see": reading the head and then the page separately could report a
        // revision the caller never received, and the revision it names is the
        // one a later write is compared against.
        let page = self.notes.revisions(1)?;
        let head = page.first().cloned();
        let mut result = serde_json::json!({
            "schema_version": 1,
            "status": "ok",
            "op": "read",
            "scope": frozen.scope_id,
            "revision": head.as_ref().map(|note| note.revision).unwrap_or(0),
            "head": head.as_ref().map(Self::note_view),
            "visible": head.as_ref().filter(|note| note.visible).map(Self::note_view),
            "journal_page": page.iter().map(Self::note_view).collect::<Vec<_>>(),
            "raw_history": "original raw events of this branch stay readable through history.query by seq or event_id",
        });
        if let FrozenOp::Read { expected_revision: Some(expected) } = &frozen.op
            && result["revision"].as_u64() != Some(*expected)
        {
            result["expected_revision"] = (*expected).into();
            result["revision_changed"] = true.into();
            result["message"] = "笔记本版本已变化，返回的是当前版本和内容。".into();
        }
        Ok((result, OperationOutcome::Succeeded))
    }

    fn armed(&self, frozen: &FrozenInput) -> Result<serde_json::Value> {
        let request: RolloverRequest = self
            .registry
            .request_rollover(frozen.scope_id)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(serde_json::json!({
            "armed": true,
            "scope": request.scope_id,
            "requested_at_ms": request.requested_at_ms,
        }))
    }

    fn write_note(&self, frozen: &FrozenInput) -> Result<(serde_json::Value, OperationOutcome)> {
        self.check_scope(frozen)?;
        let current_head = self.notes.head()?;
        let current_rev = current_head.as_ref().map(|note| note.revision).unwrap_or(0);
        let existing_visible = current_head
            .as_ref()
            .filter(|note| note.visible)
            .map(|note| note.text.as_str())
            .unwrap_or("");
        let (note, op, arm_rollover) = match &frozen.op {
            FrozenOp::Replace { expected_revision, text } => (
                self.notes.replace(*expected_revision, text, NoteSource::Tool)?,
                "replace",
                true,
            ),
            FrozenOp::Append { expected_revision, text, rollover } => {
                if current_rev != *expected_revision {
                    return Err(NotesError::StaleRevision {
                        expected: *expected_revision,
                        current: current_head.map(|note| note.revision),
                    }.into());
                }
                let merged = merge_note_append(existing_visible, text);
                (
                    self.notes.replace(*expected_revision, &merged, NoteSource::Tool)?,
                    "append",
                    *rollover,
                )
            }
            FrozenOp::UpsertSection { expected_revision, section, text, rollover } => {
                if current_rev != *expected_revision {
                    return Err(NotesError::StaleRevision {
                        expected: *expected_revision,
                        current: current_head.map(|note| note.revision),
                    }.into());
                }
                let merged = merge_note_upsert_section(existing_visible, section, text)
                    .context("invalid section title")?;
                (
                    self.notes.replace(*expected_revision, &merged, NoteSource::Tool)?,
                    "upsert_section",
                    *rollover,
                )
            }
            FrozenOp::RemoveSection { expected_revision, section, rollover } => {
                if current_rev != *expected_revision {
                    return Err(NotesError::StaleRevision {
                        expected: *expected_revision,
                        current: current_head.map(|note| note.revision),
                    }.into());
                }
                let Some(merged) = merge_note_remove_section(existing_visible, section) else {
                    return Ok((
                        serde_json::json!({
                            "schema_version": 1,
                            "status": "failed",
                            "error": {
                                "code": "section_not_found",
                                "message": format!("section '{section}' does not exist in revision {current_rev}; notebook unchanged"),
                                "current_revision": current_rev,
                            },
                        }),
                        OperationOutcome::Failed,
                    ));
                };
                let next = if merged.trim().is_empty() {
                    self.notes.clear(*expected_revision)?
                } else {
                    self.notes.replace(*expected_revision, &merged, NoteSource::Tool)?
                };
                (next, "remove_section", *rollover)
            }
            FrozenOp::Clear { expected_revision } => {
                (self.notes.clear(*expected_revision)?, "clear", true)
            }
            _ => anyhow::bail!("write_note called for a non-writing operation"),
        };
        let armed = if arm_rollover {
            self.armed(frozen)?
        } else {
            serde_json::json!({
                "armed": false,
                "scope": frozen.scope_id,
            })
        };
        Ok((
            serde_json::json!({
                "schema_version": 1,
                "status": "ok",
                "op": op,
                "scope": frozen.scope_id,
                "note": Self::note_view(&note),
                "rollover": armed,
            }),
            OperationOutcome::Succeeded,
        ))
    }

    /// A refused write is reported with its exact cause and the journal stays
    /// untouched; the caller re-reads the head and tries again.
    fn refused(&self, error: &NotesError) -> serde_json::Value {
        let (code, message) = match error {
            NotesError::Oversize { .. } => ("note_oversize", error.to_string()),
            NotesError::StaleRevision { current, .. } => {
                let mut err = serde_json::json!({
                    "code": "stale_revision", "message": error.to_string(),
                    "current_revision": current.map(json_number),
                });
                // 冲突后可能又有写入，预览与最新版本号必须来自同一条记录。
                match self.notes.head() {
                    Ok(Some(head)) => {
                        const PREVIEW: usize = 2000;
                        let mut chars = head.text.chars();
                        err["current_revision"] = json_number(head.revision);
                        err["current_visible"] = head.visible.into();
                        err["current_preview"] = chars.by_ref().take(PREVIEW).collect::<String>().into();
                        err["current_preview_truncated"] = chars.next().is_some().into();
                    }
                    Ok(None) => {}
                    Err(_) => err["preview_unavailable"] = true.into(),
                }
                return serde_json::json!({
                    "schema_version": 1,
                    "status": "failed",
                    "error": err,
                });
            }
            NotesError::Empty => ("note_empty", error.to_string()),
            NotesError::ScopeMismatch { .. } => ("scope_mismatch", error.to_string()),
            NotesError::AlreadyJournaled { .. } => ("already_journaled", error.to_string()),
            NotesError::Storage(_) => ("storage_failed", error.to_string()),
        };
        serde_json::json!({
            "schema_version": 1,
            "status": "failed",
            "error": {"code": code, "message": message},
        })
    }

    fn query(&self, frozen: &FrozenInput) -> Result<(serde_json::Value, OperationOutcome, EffectStatus)> {
        match &frozen.op {
            FrozenOp::Read { .. } => {
                let (result, outcome) = self.read(frozen)?;
                Ok((result, outcome, EffectStatus::None))
            }
            FrozenOp::Rollover => {
                self.check_scope(frozen)?;
                let armed = self.armed(frozen)?;
                Ok((
                    serde_json::json!({
                        "schema_version": 1,
                        "status": "ok",
                        "op": "rollover",
                        "scope": frozen.scope_id,
                        "rollover": armed,
                    }),
                    OperationOutcome::Succeeded,
                    EffectStatus::None,
                ))
            }
            FrozenOp::Replace { .. }
            | FrozenOp::Append { .. }
            | FrozenOp::UpsertSection { .. }
            | FrozenOp::RemoveSection { .. }
            | FrozenOp::Clear { .. } => match self.write_note(frozen) {
                Ok((result, outcome)) => {
                    let effect = if outcome == OperationOutcome::Succeeded {
                        EffectStatus::Complete
                    } else {
                        EffectStatus::None
                    };
                    Ok((result, outcome, effect))
                }
                Err(error) => {
                    if let Some(notes) = error.downcast_ref::<NotesError>() {
                        return Ok((self.refused(notes), OperationOutcome::Failed, EffectStatus::None));
                    }
                    Err(error)
                }
            },
        }
    }

    fn operation_parts(
        &self,
        invocation: &NativeTaskInvocation,
        frozen: &FrozenInput,
        input_ref: ObjectRef,
    ) -> Result<(OperationRecord, AttemptRecord)> {
        let artifact_digest = shenko_kernel::native_artifact::native_artifact_digest()?;
        let writes = matches!(
            frozen.op,
            FrozenOp::Replace { .. }
                | FrozenOp::Append { .. }
                | FrozenOp::UpsertSection { .. }
                | FrozenOp::RemoveSection { .. }
                | FrozenOp::Clear { .. }
        );
        let scope_id = frozen.scope_id;
        let bindings = ResourceBindings {
            provider: "store.context_notes.v1".into(),
            account_identity: String::new(),
            runtime_node: invocation.task_invocation.node_id.to_string(),
            mount_generation: 0,
            capability_level: if writes {
                "read_write_own_subject_notes".into()
            } else {
                "read_only_own_subject_notes".into()
            },
            extra: serde_json::json!({"scope_id": scope_id}),
        };
        let resource = self.seal(&bindings, "notebook-query-binding")?;
        let acceptance = self.seal(
            &"the branch journal head after this operation names the exact applied revision, or the operation reports its refusal with the unchanged head",
            "notebook-acceptance",
        )?;
        let retry = self.seal(
            &"reads re-read the same immutable journal; a write is never appended twice — recovery compares the journal head with the frozen expected revision",
            "notebook-retry",
        )?;
        let contract_digest = Digest::blake3(CONTRACT);
        let version = VersionRef {
            artifact: ArtifactRef {
                digest: artifact_digest.clone(),
                locator: format!("builtin:{DEFINITION_KIND}-v1"),
            },
            symbol: "context.notebook.execute".into(),
            schema: SchemaRef {
                name: "context-notebook-observation-v1".into(),
                major: 1,
                digest: shenko_kernel::native_artifact::native_schema_digest("context-notebook-observation-v1", 1),
            },
        };
        let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
        let operation = OperationRecord {
            record_schema_version: 1,
            operation_id: invocation.operation_id,
            record_revision: RecordRevision(0),
            task_id: invocation.task_invocation.task_id,
            logical_key: "native-handler".into(),
            operation_name: OPERATION_NAME.into(),
            input_schema_version: 1,
            output_schema_version: 1,
            input_digest: input_ref.digest.clone(),
            final_input_ref: input_ref,
            contract_ref: OperationContractRef {
                plugin_id: Self::plugin_id(),
                artifact_digest,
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

    fn observe(
        &self,
        operation: &OperationRecord,
        attempt: &AttemptRecord,
        frozen: &FrozenInput,
    ) -> Result<OperationRecord> {
        let (result, outcome, effect) = self.query(frozen)?;
        let bytes = serde_json::to_vec(&result)?;
        let raw = self.seal_bytes(&bytes, "notebook-observation")?;
        let evidence = EvidenceReceipt {
            record_schema_version: 1,
            receipt_id: EntityId::new(),
            operation_id: Some(operation.operation_id),
            attempt_id: Some(attempt.attempt_id),
            source_id: OPERATION_NAME.into(),
            source_instance_id: attempt.node_id.to_string(),
            source_event_key: Some(format!("context-notebook:{}", attempt.attempt_id)),
            producer_epoch: Some(attempt.epoch.0),
            producer_schema_version: Some("1".into()),
            raw_ref: raw.clone(),
            decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
            decode_status: DecodeStatus::Decoded,
            observation_level: None,
            normalized_ref: Some(raw),
            observed_at: Some(chrono::Utc::now()),
            received_commit: operation.prepared_commit,
        };
        self.store
            .record_external_evidence(operation.operation_id, attempt.attempt_id, evidence, Some(outcome), effect)
    }

    /// Recovery of a write settles from evidence; it never appends a second
    /// revision. A journal that still shows the frozen expected revision did
    /// not apply; a journal that moved past it is reported as not applied by
    /// this attempt, so a later note write cannot be mistaken for a replay.
    fn settle_write_after_crash(
        &self,
        operation: &OperationRecord,
        attempt: &AttemptRecord,
        frozen: &FrozenInput,
    ) -> Result<OperationRecord> {
        let head = self.notes.head()?;
        let expected = match &frozen.op {
            FrozenOp::Replace { expected_revision, .. }
            | FrozenOp::Append { expected_revision, .. }
            | FrozenOp::UpsertSection { expected_revision, .. }
            | FrozenOp::RemoveSection { expected_revision, .. }
            | FrozenOp::Clear { expected_revision } => *expected_revision,
            _ => 0,
        };
        let applied = head.as_ref().is_some_and(|note| note.revision > expected);
        let result = serde_json::json!({
            "schema_version": 1,
            "status": if applied { "unknown" } else { "failed" },
            "op": match &frozen.op {
                FrozenOp::Replace { .. } => "replace",
                FrozenOp::Append { .. } => "append",
                FrozenOp::UpsertSection { .. } => "upsert_section",
                FrozenOp::RemoveSection { .. } => "remove_section",
                FrozenOp::Clear { .. } => "clear",
                _ => "unknown",
            },
            "scope": frozen.scope_id,
            "recovery": {
                "expected_revision": expected,
                "current_revision": head.as_ref().map(|note| note.revision),
                "reapplied": false,
                "detail": if applied {
                    "the journal advanced past the frozen expectation; whether this attempt or another writer advanced it is unknown, so nothing is appended again"
                } else {
                    "the journal still shows the frozen expectation; this attempt never applied and nothing is appended again"
                },
            },
        });
        let raw = self.seal_bytes(&serde_json::to_vec(&result)?, "notebook-recovery-observation")?;
        let evidence = EvidenceReceipt {
            record_schema_version: 1,
            receipt_id: EntityId::new(),
            operation_id: Some(operation.operation_id),
            attempt_id: Some(attempt.attempt_id),
            source_id: OPERATION_NAME.into(),
            source_instance_id: attempt.node_id.to_string(),
            source_event_key: Some(format!("context-notebook-recovery:{}", attempt.attempt_id)),
            producer_epoch: Some(attempt.epoch.0),
            producer_schema_version: Some("1".into()),
            raw_ref: raw.clone(),
            decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
            decode_status: DecodeStatus::Decoded,
            observation_level: None,
            normalized_ref: Some(raw),
            observed_at: Some(chrono::Utc::now()),
            received_commit: operation.prepared_commit,
        };
        self.store.record_external_evidence(
            operation.operation_id,
            attempt.attempt_id,
            evidence,
            Some(OperationOutcome::Failed),
            EffectStatus::Unknown,
        )
    }

    async fn run(&self, mut invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        ensure!(
            invocation.task.kind == DEFINITION_KIND
                && invocation.task.definition_version == DEFINITION_VERSION,
            "notebook_task_identity_mismatch"
        );
        let (head, _) = self.store.load_subject(invocation.task.agent_id)?;
        let step_id = invocation
            .task
            .created_by_step_id
            .context("notebook_task_has_no_subject_step")?;
        self.store
            .get_step(&head.branch_id, step_id)?
            .context("notebook_task_origin_is_outside_current_subject_branch")?;
        let frozen = self.freeze(std::mem::take(&mut invocation.input), EntityId(head.branch_id.0))
            .map_err(shenko_kernel::task::NativeInputError::invalid)?;
        let input_ref = self.seal(&frozen, "notebook-frozen-input")?;
        let (mut operation, mut attempt) =
            self.operation_parts(&invocation, &frozen, input_ref)?;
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

fn json_number(revision: u64) -> serde_json::Value {
    serde_json::Value::Number(revision.into())
}

#[async_trait]
impl NativeTaskHandler for ContextNotebookHandler {
    fn input_schema(&self) -> serde_json::Value {
        shenko_types::tool::parameters_for::<NotebookInput>()
    }

    fn shell_command(&self) -> Option<ShellCommand> {
        Some(ShellCommand {
            name: "notebook".into(),
            positional: vec!["op".into(), "text".into()],
        })
    }

    fn descriptor(&self) -> anyhow::Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: DEFINITION_KIND.into(),
            definition_version: DEFINITION_VERSION,
            implementation_ref: ImplementationRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "native-context-notebook/1".into(),
            authority_refs: vec!["store.context_notes.read_write.own_subject/v1".into()],
            prompt_section: Some(
                "context.notebook/v1 是你自己这条线的工作笔记和换窗口工具（不会调用摘要模型，也不会改写原话历史）。读取：{\"op\":\"read\"}。按小节更新（不动其他小节，默认不换窗口，想顺便换窗口可加 \"rollover\":true）：{\"op\":\"upsert_section\",\"expected_revision\":<revision>,\"section\":\"小节标题\",\"text\":\"...\"}；删掉某个小节：{\"op\":\"remove_section\",\"expected_revision\":<revision>,\"section\":\"小节标题\"}；末尾追加：{\"op\":\"append\",\"expected_revision\":<revision>,\"text\":\"...\"}。整篇重写并请求换窗口：{\"op\":\"replace\",\"expected_revision\":<revision，0 表示还没有>,\"text\":\"...\"}。清空笔记：{\"op\":\"clear\",\"expected_revision\":<revision>}。只请求换新窗口：{\"op\":\"rollover\"}。笔记最多 16384 字节，超长或 revision 过期会被拒掉，原来的内容不变。更早的原话随时可以用 history.query 按 seq 或 event_id 查。"
                    .into(),
            ),
        })
    }

    fn effect_contracts(&self) -> anyhow::Result<Vec<EffectContract>> {
        let descriptor = self.descriptor()?;
        Ok(vec![EffectContractBuilder::new(
            descriptor.implementation_ref.plugin_id,
            descriptor.implementation(),
            OPERATION_NAME,
            descriptor.definition_version,
        )
        .resource("store_context_notes", "own_subject", ResourceAccess::Write)
        // A repeat under the same expected revision is refused by the
        // compare-and-append, so the key makes a retry safe rather than
        // pretending the write is naturally idempotent.
        .idempotency(IdempotencyGuarantee::Strict {
            key_namespace: "store.context_notes.expected_revision".into(),
            max_age_secs: 3600,
        })
        .checkpoint(CheckpointContract {
            capturable: Vec::new(),
            excluded: vec!["journaled note revisions".into()],
            coordinated: false,
            consistency: "compare-and-append on the expected revision".into(),
        })
        .lifecycle(LifecycleContract {
            on_upgrade: "an in-flight note write settles by reading the same journal; it is never appended twice".into(),
            on_uninstall: "the definition is withdrawn; journaled notes and raw history stay readable".into(),
            on_crash: "recovery compares the journal head with the frozen expected revision and appends nothing".into(),
            receipt_readable_after_removal: true,
        })
        .basis(GuaranteeBasis::ClaimOnly)
        .build()])
    }

    fn capabilities(&self) -> Vec<NativeCapabilityDeclaration> {
        vec![NativeCapabilityDeclaration {
            capability_id: "native.context.notebook".into(),
            version: "1".into(),
            description: "Read, upsert/remove sections, append, replace or clear this branch's journaled working notes and request a new context window at the next safe boundary; no summarization model is called".into(),
            usage: Some("context.notebook:1 {\"op\":\"read\"|\"upsert_section\"|\"remove_section\"|\"append\"|\"replace\"|\"clear\"|\"rollover\"}".into()),
        }]
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        self.run(invocation).await
    }

    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> Result<OperationRecord> {
        let operation = self.store.external_operation(operation_id)?;
        ensure!(
            operation.task_id == task.task_id && operation.operation_name == OPERATION_NAME,
            "original_operation_contract_mismatch"
        );
        if operation.state == OperationState::Resolved {
            return Ok(operation);
        }
        let attempt = self.store.external_operation_attempt(operation_id)?;
        if operation.state != OperationState::InFlight
            || attempt.dispatch_stage != AttemptDispatchStage::Armed
        {
            // Existing unknown/conflict evidence is authoritative.
            return Ok(operation);
        }
        let frozen = self.frozen(&operation)?;
        match frozen.op {
            FrozenOp::Read { .. } | FrozenOp::Rollover => self.observe(&operation, &attempt, &frozen),
            FrozenOp::Replace { .. }
            | FrozenOp::Append { .. }
            | FrozenOp::UpsertSection { .. }
            | FrozenOp::RemoveSection { .. }
            | FrozenOp::Clear { .. } => {
                self.settle_write_after_crash(&operation, &attempt, &frozen)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_context_policy::StoreNotesJournal;

    #[test]
    fn read_and_rollover_accept_default_zero_revision_and_empty_text_only() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-notebook-freeze-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
        let scope = EntityId::new();
        let handler = ContextNotebookHandler::new(
            Arc::clone(&store),
            Arc::new(StoreNotesJournal::new(Arc::clone(&store), scope)),
            Arc::new(PolicyRegistry::with_ledger(shenko_context_policy::WindowLedger::new(Arc::new(
                shenko_context_policy::StoreWindowLog::new(Arc::clone(&store), scope),
            )))),
        );
        assert!(matches!(
            handler.freeze(serde_json::json!({"op":"read","expected_revision":0,"text":""}), scope)?.op,
            FrozenOp::Read { expected_revision: None }
        ));
        assert!(matches!(
            handler.freeze(serde_json::json!({"op":"rollover","expected_revision":0}), scope)?.op,
            FrozenOp::Rollover
        ));
        assert!(matches!(
            handler.freeze(serde_json::json!({"op":"clear","expected_revision":1,"text":""}), scope)?.op,
            FrozenOp::Clear { expected_revision: 1 }
        ));
        handler.notes.replace(0, "第一版", NoteSource::Tool)?;
        let current = handler.freeze(serde_json::json!({"op":"read","expected_revision":1}), scope)?;
        assert!(handler.read(&current)?.0.get("revision_changed").is_none());
        let stale = handler.freeze(serde_json::json!({"op":"read","expected_revision":2}), scope)?;
        let (result, outcome) = handler.read(&stale)?;
        assert_eq!(outcome, OperationOutcome::Succeeded);
        assert_eq!(result["revision"], 1);
        assert_eq!(result["visible"]["text"], "第一版");
        assert_eq!(result["revision_changed"], true);
        assert!(handler.freeze(serde_json::json!({"op":"read","text":"non-empty"}), scope).is_err());
        drop(handler);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn stale_revision_includes_head_revision_and_bounded_preview() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-notebook-stale-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
        let scope = EntityId::new();
        let journal = Arc::new(StoreNotesJournal::new(Arc::clone(&store), scope));
        let long_body = format!(
            "## 现状摘要\n已完成第一阶段核查。\n\n## 待办清单\n{}",
            "细节条目。".repeat(600)
        );
        let head = journal.replace(0, &long_body, NoteSource::Tool)?;
        let handler = ContextNotebookHandler::new(
            Arc::clone(&store),
            journal,
            Arc::new(PolicyRegistry::new()),
        );
        let refused = handler.refused(&NotesError::StaleRevision {
            expected: 0,
            current: Some(head.revision),
        });
        assert_eq!(refused["status"], serde_json::json!("failed"));
        assert_eq!(refused["error"]["code"], serde_json::json!("stale_revision"));
        assert_eq!(
            refused["error"]["current_revision"],
            serde_json::json!(head.revision)
        );
        assert_eq!(
            refused["error"]["current_preview_truncated"],
            serde_json::json!(true)
        );
        let preview = refused["error"]["current_preview"]
            .as_str()
            .expect("current_preview string");
        assert!(preview.starts_with("## 现状摘要"), "{preview}");
        assert_eq!(preview.chars().count(), 2000);
        drop(handler);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }
}
