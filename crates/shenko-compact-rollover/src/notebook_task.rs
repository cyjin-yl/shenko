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
    MAX_NOTE_BYTES, NoteRevision, NoteSectionSize, NoteSource, NotesError, NotesJournal,
    PolicyRegistry, RolloverRequest, format_section_size_summary, merge_note_append,
    merge_note_remove_section, merge_note_upsert_section, normalize_section_title,
    note_usage_percent, notebook_section_sizes, truncate_section_label,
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

/// Upper bound accepted during input freeze so normal oversize writes (>16384B)
/// still reach `write_note` and return a structured `note_oversize` receipt
/// with per-section byte breakdown, while rejecting absurdly huge payloads early.
const MAX_FROZEN_NOTE_INPUT_BYTES: usize = MAX_NOTE_BYTES * 8;

/// Maximum section items serialized into any receipt JSON array (`read`,
/// `note_oversize`, `stale_revision`).
const MAX_RECEIPT_SECTIONS: usize = 32;

/// Maximum serialized JSON bytes per section array in a receipt so even
/// pathological inputs (e.g. 12,000 tiny headings or giant titles) stay far
/// below `shenko-store`'s 512 KiB normalized-evidence T2 limit.
const MAX_RECEIPT_SECTIONS_BYTES: usize = 16 * 1024;

/// Maximum single section label bytes kept inside a receipt entry.
const MAX_RECEIPT_SECTION_TITLE_BYTES: usize = 512;

fn bounded_sections_json(sections: &[NoteSectionSize]) -> (Vec<serde_json::Value>, usize, usize) {
    let mut kept = Vec::with_capacity(sections.len().min(MAX_RECEIPT_SECTIONS));
    let mut used_bytes = 2usize; // "[]"
    let mut omitted_count = 0usize;
    let mut omitted_bytes = 0usize;

    for entry in sections {
        if kept.len() >= MAX_RECEIPT_SECTIONS {
            omitted_count += 1;
            omitted_bytes = omitted_bytes.saturating_add(entry.bytes);
            continue;
        }
        let mut item = serde_json::json!({
            "label": truncate_section_label(&entry.label, 96),
            "bytes": entry.bytes,
            "percent": entry.percent,
        });
        if let Some(section) = &entry.section
            && section.len() <= MAX_RECEIPT_SECTION_TITLE_BYTES
        {
            item["section"] = serde_json::Value::String(section.clone());
        }
        let item_bytes = serde_json::to_vec(&item)
            .map(|encoded| encoded.len())
            .unwrap_or(usize::MAX);
        if used_bytes.saturating_add(item_bytes).saturating_add(1) <= MAX_RECEIPT_SECTIONS_BYTES {
            used_bytes = used_bytes.saturating_add(item_bytes).saturating_add(1);
            kept.push(item);
        } else {
            omitted_count += 1;
            omitted_bytes = omitted_bytes.saturating_add(entry.bytes);
        }
    }
    (kept, omitted_count, omitted_bytes)
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct NotebookInput {
    op: NotebookOp,
    /// Latest working notebook revision (NOT session event seq; 0 only when no notebook revision exists yet). Incremental ops (upsert_section/remove_section/append) can reuse the latest revision from step notebook status, rollover reminder, or last receipt; before full replace, read the latest revision first if you have not seen its full text.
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
                    text.len() <= MAX_FROZEN_NOTE_INPUT_BYTES,
                    "note text of {} UTF-8 bytes exceeds the {MAX_NOTE_BYTES}-byte limit (and the {MAX_FROZEN_NOTE_INPUT_BYTES}-byte input cap); the previous note is unchanged",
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
                    text.len() <= MAX_FROZEN_NOTE_INPUT_BYTES,
                    "appended text of {} UTF-8 bytes exceeds the {MAX_NOTE_BYTES}-byte limit (and the {MAX_FROZEN_NOTE_INPUT_BYTES}-byte input cap); the previous note is unchanged",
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
                    text.len() <= MAX_FROZEN_NOTE_INPUT_BYTES,
                    "section text of {} UTF-8 bytes exceeds the {MAX_NOTE_BYTES}-byte limit (and the {MAX_FROZEN_NOTE_INPUT_BYTES}-byte input cap); the previous note is unchanged",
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
        let bytes = if note.visible { note.text.len() } else { 0 };
        serde_json::json!({
            "revision": note.revision,
            "visible": note.visible,
            "bytes": bytes,
            "limit_bytes": MAX_NOTE_BYTES,
            "usage_percent": note_usage_percent(bytes),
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
        let visible_note = head.as_ref().filter(|note| note.visible);
        let bytes = visible_note.map_or(0, |note| note.text.len());
        let all_sections = visible_note
            .map(|note| notebook_section_sizes(&note.text))
            .unwrap_or_default();
        let (sections, sections_omitted_count, sections_omitted_bytes) =
            bounded_sections_json(&all_sections);
        let mut result = serde_json::json!({
            "schema_version": 1,
            "status": "ok",
            "op": "read",
            "scope": frozen.scope_id,
            "revision": head.as_ref().map(|note| note.revision).unwrap_or(0),
            "bytes": bytes,
            "limit_bytes": MAX_NOTE_BYTES,
            "usage_percent": note_usage_percent(bytes),
            "sections": sections,
            "sections_omitted_count": sections_omitted_count,
            "sections_omitted_bytes": sections_omitted_bytes,
            "head": head.as_ref().map(Self::note_view),
            "visible": visible_note.map(Self::note_view),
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
            FrozenOp::Replace { expected_revision, text } => {
                if current_rev != *expected_revision {
                    return Err(NotesError::StaleRevision {
                        expected: *expected_revision,
                        current: current_head.map(|note| note.revision),
                    }.into());
                }
                if text.len() > MAX_NOTE_BYTES {
                    return Ok((
                        self.refused_oversize(
                            text.len(),
                            MAX_NOTE_BYTES,
                            current_head.as_ref(),
                            Some(text),
                        ),
                        OperationOutcome::Failed,
                    ));
                }
                (
                    self.notes.replace(*expected_revision, text, NoteSource::Tool)?,
                    "replace",
                    true,
                )
            }
            FrozenOp::Append { expected_revision, text, rollover } => {
                if current_rev != *expected_revision {
                    return Err(NotesError::StaleRevision {
                        expected: *expected_revision,
                        current: current_head.map(|note| note.revision),
                    }.into());
                }
                let merged = merge_note_append(existing_visible, text);
                if merged.len() > MAX_NOTE_BYTES {
                    return Ok((
                        self.refused_oversize(
                            merged.len(),
                            MAX_NOTE_BYTES,
                            current_head.as_ref(),
                            Some(&merged),
                        ),
                        OperationOutcome::Failed,
                    ));
                }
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
                if merged.len() > MAX_NOTE_BYTES {
                    return Ok((
                        self.refused_oversize(
                            merged.len(),
                            MAX_NOTE_BYTES,
                            current_head.as_ref(),
                            Some(&merged),
                        ),
                        OperationOutcome::Failed,
                    ));
                }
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
        let bytes = if note.visible { note.text.len() } else { 0 };
        Ok((
            serde_json::json!({
                "schema_version": 1,
                "status": "ok",
                "op": op,
                "scope": frozen.scope_id,
                "revision": note.revision,
                "bytes": bytes,
                "limit_bytes": MAX_NOTE_BYTES,
                "usage_percent": note_usage_percent(bytes),
                "note": Self::note_view(&note),
                "rollover": armed,
            }),
            OperationOutcome::Succeeded,
        ))
    }

    fn refused_oversize(
        &self,
        attempted_bytes: usize,
        limit_bytes: usize,
        current_head: Option<&NoteRevision>,
        attempted_text: Option<&str>,
    ) -> serde_json::Value {
        let current_revision = current_head.map_or(0, |note| note.revision);
        let current_visible = current_head
            .filter(|note| note.visible)
            .map(|note| note.text.as_str())
            .unwrap_or("");
        let current_bytes = current_visible.len();
        let over_by_bytes = attempted_bytes.saturating_sub(limit_bytes);
        let current_sections = notebook_section_sizes(current_visible);
        let attempted_sections = attempted_text.map(notebook_section_sizes);

        let mut message = format!(
            "note of {attempted_bytes} UTF-8 bytes exceeds the {limit_bytes}-byte limit (over by {over_by_bytes} bytes); the previous note (revision {current_revision}, {current_bytes}/{limit_bytes} bytes) is unchanged."
        );
        if !current_sections.is_empty() {
            message.push_str(" 当前各小节大小：");
            message.push_str(&format_section_size_summary(&current_sections, 12));
            message.push('。');
        }
        if let Some(sections) = attempted_sections.as_ref().filter(|sections| !sections.is_empty()) {
            message.push_str(" 本次拟写入后各小节大小：");
            message.push_str(&format_section_size_summary(sections, 12));
            message.push('。');
        }
        message.push_str(&format!(
            " 可用 remove_section 删除陈旧小节或用 upsert_section 精简后再写（expected_revision={current_revision}）；若要整篇 replace 且尚未读过 revision={current_revision} 的完整正文，请先 read 再重写。"
        ));

        let (current_sections_json, current_omitted_count, current_omitted_bytes) =
            bounded_sections_json(&current_sections);
        let mut err = serde_json::json!({
            "code": "note_oversize",
            "message": message,
            "current_revision": current_revision,
            "current_bytes": current_bytes,
            "attempted_bytes": attempted_bytes,
            "limit_bytes": limit_bytes,
            "over_by_bytes": over_by_bytes,
            "current_sections": current_sections_json,
            "current_sections_omitted_count": current_omitted_count,
            "current_sections_omitted_bytes": current_omitted_bytes,
        });
        if let Some(sections) = attempted_sections {
            let (attempted_sections_json, attempted_omitted_count, attempted_omitted_bytes) =
                bounded_sections_json(&sections);
            err["attempted_sections"] = serde_json::Value::Array(attempted_sections_json);
            err["attempted_sections_omitted_count"] = attempted_omitted_count.into();
            err["attempted_sections_omitted_bytes"] = attempted_omitted_bytes.into();
        }
        serde_json::json!({
            "schema_version": 1,
            "status": "failed",
            "error": err,
        })
    }

    /// A refused write is reported with its exact cause and the journal stays
    /// untouched; the caller re-reads the head and tries again.
    fn refused(&self, error: &NotesError) -> serde_json::Value {
        let (code, message) = match error {
            NotesError::Oversize { bytes, limit } => {
                let current_head = self.notes.head().ok().flatten();
                return self.refused_oversize(*bytes, *limit, current_head.as_ref(), None);
            }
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
                        let bytes = if head.visible { head.text.len() } else { 0 };
                        let all_sections = if head.visible {
                            notebook_section_sizes(&head.text)
                        } else {
                            Vec::new()
                        };
                        let (sections_json, omitted_count, omitted_bytes) =
                            bounded_sections_json(&all_sections);
                        err["current_revision"] = json_number(head.revision);
                        err["current_visible"] = head.visible.into();
                        err["current_bytes"] = bytes.into();
                        err["limit_bytes"] = MAX_NOTE_BYTES.into();
                        err["current_usage_percent"] = note_usage_percent(bytes).into();
                        err["current_sections"] = serde_json::Value::Array(sections_json);
                        err["current_sections_omitted_count"] = omitted_count.into();
                        err["current_sections_omitted_bytes"] = omitted_bytes.into();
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
                "context.notebook/v1 是你自己这条线的工作笔记和换窗口工具（不会调用摘要模型，也不会改写原话历史）。读取：{\"op\":\"read\"}。按小节更新（不动其他小节，默认不换窗口，想顺便换窗口可加 \"rollover\":true）：{\"op\":\"upsert_section\",\"expected_revision\":<revision>,\"section\":\"小节标题\",\"text\":\"...\"}；删掉某个小节：{\"op\":\"remove_section\",\"expected_revision\":<revision>,\"section\":\"小节标题\"}；末尾追加：{\"op\":\"append\",\"expected_revision\":<revision>,\"text\":\"...\"}。整篇重写并请求换窗口：{\"op\":\"replace\",\"expected_revision\":<revision，0 仅表示从未建过>,\"text\":\"...\"}。清空笔记：{\"op\":\"clear\",\"expected_revision\":<revision>}。只请求换新窗口：{\"op\":\"rollover\"}。expected_revision 必须是当前工作笔记最新 revision（不是事件 seq）；增量操作（upsert_section / remove_section / append）可直接取本轮工作笔记状态/切窗提醒或上次 context.notebook 回执返回的 revision，无需反复 read，但整篇 replace 前若尚未读过当前最新 revision 的完整正文，必须先 read 确认最新内容再重写，避免覆盖未读修改。笔记最多 16384 字节，已用偏高时优先用 remove_section / upsert_section 整理精简；超长拒收会返回各小节字节分布，revision 过期会返回最新 revision，原内容均不变。更早的原话随时可以用 history.query 按 seq 或 event_id 查。"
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
        assert_eq!(refused["error"]["current_bytes"], serde_json::json!(long_body.len()));
        assert_eq!(refused["error"]["limit_bytes"], serde_json::json!(MAX_NOTE_BYTES));
        assert!(refused["error"]["current_sections"].as_array().is_some_and(|a| a.len() == 2));
        drop(handler);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn write_and_read_receipts_report_revision_bytes_and_sections() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-notebook-receipts-{}", EntityId::new()));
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

        let frozen_upsert = handler.freeze(
            serde_json::json!({
                "op": "upsert_section",
                "expected_revision": 0,
                "section": "当前任务",
                "text": "完成接口核对。"
            }),
            scope,
        )?;
        let (write_res, outcome, _) = handler.query(&frozen_upsert)?;
        assert_eq!(outcome, OperationOutcome::Succeeded);
        assert_eq!(write_res["revision"], 1);
        assert_eq!(write_res["limit_bytes"], MAX_NOTE_BYTES);
        let written_bytes = write_res["bytes"].as_u64().expect("bytes u64");
        assert!(written_bytes > 0);
        assert_eq!(write_res["note"]["bytes"], written_bytes);
        assert_eq!(write_res["note"]["limit_bytes"], MAX_NOTE_BYTES);

        let frozen_read = handler.freeze(serde_json::json!({"op": "read"}), scope)?;
        let (read_res, read_outcome, _) = handler.query(&frozen_read)?;
        assert_eq!(read_outcome, OperationOutcome::Succeeded);
        assert_eq!(read_res["revision"], 1);
        assert_eq!(read_res["bytes"], written_bytes);
        assert_eq!(read_res["limit_bytes"], MAX_NOTE_BYTES);
        let sections = read_res["sections"].as_array().expect("sections array");
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0]["section"], "当前任务");
        assert_eq!(sections[0]["bytes"], written_bytes);

        drop(handler);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn note_oversize_reports_current_and_attempted_section_sizes() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-notebook-oversize-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
        let scope = EntityId::new();
        let journal = Arc::new(StoreNotesJournal::new(Arc::clone(&store), scope));
        let base_body = format!(
            "## 旧构建日志\n{}\n\n## 当前待办\n保留关键里程碑。",
            "日志条目。".repeat(950),
        );
        assert!(base_body.len() > 14_000 && base_body.len() < MAX_NOTE_BYTES);
        let head = journal.replace(0, &base_body, NoteSource::Tool)?;
        let handler = ContextNotebookHandler::new(
            Arc::clone(&store),
            Arc::clone(&journal) as Arc<dyn NotesJournal>,
            Arc::new(PolicyRegistry::with_ledger(
                shenko_context_policy::WindowLedger::new(Arc::new(
                    shenko_context_policy::StoreWindowLog::new(Arc::clone(&store), scope),
                )),
            )),
        );

        // 1. Append triggering note_oversize reports both current and attempted section distributions.
        let frozen_append = handler.freeze(
            serde_json::json!({
                "op": "append",
                "expected_revision": head.revision,
                "text": format!("## 新增记录\n{}", "补充内容。".repeat(250)),
            }),
            scope,
        )?;
        let (res_append, outcome_append, effect_append) = handler.query(&frozen_append)?;
        assert_eq!(outcome_append, OperationOutcome::Failed);
        assert_eq!(effect_append, EffectStatus::None);
        assert_eq!(res_append["error"]["code"], "note_oversize");
        assert_eq!(res_append["error"]["current_revision"], head.revision);
        assert_eq!(res_append["error"]["current_bytes"], base_body.len());
        assert_eq!(res_append["error"]["limit_bytes"], MAX_NOTE_BYTES);
        assert!(res_append["error"]["over_by_bytes"].as_u64().is_some_and(|v| v > 0));
        let cur_sections = res_append["error"]["current_sections"].as_array().expect("current_sections");
        assert_eq!(cur_sections[0]["section"], "旧构建日志");
        let att_sections = res_append["error"]["attempted_sections"].as_array().expect("attempted_sections");
        assert!(att_sections.iter().any(|s| s["section"] == "新增记录"));
        let msg = res_append["error"]["message"].as_str().expect("message");
        assert!(msg.contains("旧构建日志") && msg.contains("新增记录"), "{msg}");

        // 2. Replace triggering note_oversize also returns structured section breakdown.
        let huge_replace = format!(
            "## 精简摘要\n{}\n\n## 超长草稿\n{}",
            "摘要。",
            "草稿正文。".repeat(1200),
        );
        assert!(huge_replace.len() > MAX_NOTE_BYTES);
        let frozen_replace = handler.freeze(
            serde_json::json!({
                "op": "replace",
                "expected_revision": head.revision,
                "text": huge_replace,
            }),
            scope,
        )?;
        let (res_replace, outcome_replace, _) = handler.query(&frozen_replace)?;
        assert_eq!(outcome_replace, OperationOutcome::Failed);
        assert_eq!(res_replace["error"]["code"], "note_oversize");
        let att_replace = res_replace["error"]["attempted_sections"].as_array().expect("attempted_sections");
        assert_eq!(att_replace[0]["section"], "超长草稿");

        // Original note stays untouched.
        assert_eq!(journal.head()?.expect("head").revision, head.revision);

        drop(handler);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[tokio::test]
    async fn note_oversize_with_many_headings_stays_under_t2_limit_and_settles() -> Result<()> {
        use shenko_types::{
            agent::CallContext,
            store::WriteBatch,
            subject::{GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState},
            task::{DispatchEligibility, TaskOutcome, TaskOwner, TaskState},
        };

        let dir = std::env::temp_dir().join(format!("shenko-notebook-t2-bound-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
        let agent = EntityId::new();
        let genesis_id = EntityId::new();
        let first_step_id = EntityId::new();
        let branch_id = BranchId::new();
        let scope = EntityId(branch_id.0);
        let ledger_id = store.ledger.ledger_id();
        let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
        let seed_obj = store
            .cas
            .seal_object(b"seed", "text/plain", "test", "raw", 1)?
            .object;
        let genesis = SubjectGenesis {
            genesis_id,
            subject_id: agent,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: seed_obj.clone(),
            initial_profile_ref: seed_obj.clone(),
            home_manifest_ref: seed_obj.clone(),
            bootstrap_event_ref: seed_obj.clone(),
            created_commit: precommit,
        };
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id: agent,
            branch_id: branch_id.clone(),
            subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration("t2-bound-test".into()),
            genesis_ref: GenesisRef { ledger_id, genesis_id },
            committed_step_no: 0,
            committed_step_id: None,
            committed_at: precommit,
            next_step_id: first_step_id,
            mode: SubjectMode::Active,
            mode_reason_ref: None,
            record_revision: RecordRevision(0),
        };
        let first_step = SubjectStep {
            step_id: first_step_id,
            branch_id: branch_id.clone(),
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
        let root_task = TaskRecord::subject_root(head.subject_root_task_id, agent, seed_obj, precommit);
        store.initialize_genesis(&genesis, &head, &first_step, &root_task)?;

        let journal = Arc::new(StoreNotesJournal::new(Arc::clone(&store), scope));
        let registry = Arc::new(PolicyRegistry::with_ledger(
            shenko_context_policy::WindowLedger::new(Arc::new(
                shenko_context_policy::StoreWindowLog::new(Arc::clone(&store), scope),
            )),
        ));
        let handler = ContextNotebookHandler::new(
            Arc::clone(&store),
            Arc::clone(&journal) as Arc<dyn NotesJournal>,
            Arc::clone(&registry),
        );

        // 12,000 tiny headings ("## a\n" = 5 bytes -> 60,000 bytes, within 128 KiB freeze cap
        // but previously serialized to > 512 KiB of JSON section entries and broke T2 settlement).
        let many_headings = "## a\n".repeat(12_000);
        assert_eq!(many_headings.len(), 60_000);
        let input = serde_json::json!({
            "op": "replace",
            "expected_revision": 0,
            "text": many_headings,
        });
        let input_ref = store
            .cas
            .seal_object(&serde_json::to_vec(&input)?, "application/json", "test", "native-input", 1)?
            .object;
        let descriptor = handler.descriptor()?;
        let task_id = EntityId::new();
        let mut memos = serde_json::Map::new();
        memos.insert(shenko_store::child::NATIVE_INPUT.into(), serde_json::json!("object"));
        let task = TaskRecord {
            record_schema_version: 1,
            task_id,
            task_revision: TaskRevision(1),
            record_revision: RecordRevision(1),
            agent_id: agent,
            conversation_id: agent,
            owner: TaskOwner::Conversation { id: agent },
            background: false,
            kind: DEFINITION_KIND.into(),
            definition_version: DEFINITION_VERSION,
            implementation_ref: descriptor.implementation_ref.clone(),
            input_ref,
            state: TaskState::Pending { reason: "ready".into() },
            abort_request: None,
            memos,
            residual_case_ids: Vec::new(),
            created_by_step_id: Some(first_step_id),
            dispatch_eligibility: DispatchEligibility::Ready,
            no_progress_crashes: 0,
            first_run_at: None,
            terminal_at: None,
            created_commit: precommit,
            updated_commit: precommit,
        };
        let mut batch = WriteBatch::new();
        batch.task_upserts.push(task.clone());
        store.commit(batch)?;
        // Attach commit authority so `complete_native_task` exercises the canonical
        // T2 path including `native_transition.rs::verify_native_evidence` (<= 512 KiB).
        {
            use shenko_types::authority::{
                CommitAdmission, CommitAuthorityGrant, CommitAuthorityGuard,
                CommitAuthorityProvider, CommitAuthorityStamp,
            };
            use shenko_types::error::ShenkoError;
            struct LocalAuth(CommitAuthorityStamp);
            struct LocalGuard(CommitAuthorityStamp);
            impl CommitAuthorityGuard for LocalGuard {
                fn stamp(&self) -> Option<&CommitAuthorityStamp> {
                    Some(&self.0)
                }
            }
            impl CommitAuthorityProvider for LocalAuth {
                fn source_id(&self) -> &str {
                    &self.0.source_id
                }
                fn prepare(
                    &self,
                    _: &CommitAdmission,
                ) -> std::result::Result<Option<CommitAuthorityGrant>, ShenkoError> {
                    Ok(None)
                }
                fn acquire(
                    &self,
                    _: Option<&CommitAuthorityGrant>,
                ) -> std::result::Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
                    Ok(Box::new(LocalGuard(self.0.clone())))
                }
            }
            let current_head = store.load_subject(agent)?.0;
            store.attach_commit_authority(Arc::new(LocalAuth(CommitAuthorityStamp {
                source_id: "local-t2-test".into(),
                holder_id: EntityId::new(),
                subject_id: agent,
                branch_id: current_head.branch_id.clone(),
                revision: Digest::blake3(b"local-t2-test"),
            })))?;
            store.activate_runtime_authority(&current_head)?;
        }
        store.start_subject_dispatcher()?;

        let claim = store
            .claim_native_task(task.task_id, descriptor.implementation_ref, false)?
            .context("claimed notebook task")?;
        let invocation = NativeTaskInvocation {
            cancellation: tokio_util::sync::CancellationToken::new(),
            context: CallContext {
                caller_instance_id: EntityId::new(),
                role_revision: "test".into(),
                task_id: Some(claim.task.task_id),
                expected_task_revision: Some(claim.task.task_revision.0),
                invocation_id: Some(claim.invocation.invocation_id),
                controller_epoch: head.controller_epoch,
                software_generation: head.software_generation.clone(),
                authority_refs: vec!["store.context_notes.read_write.own_subject/v1".into()],
                trace_id: EntityId::new(),
            },
            task_invocation: claim.invocation.clone(),
            task: claim.task.clone(),
            operation_id: claim.operation_id,
            authority: AuthorityRef {
                delegation_id: head.subject_root_task_id,
                delegation_revision: RecordRevision(0),
                decision_ref: first_step_id,
            },
            input,
            child_tools: None,
        };

        let operation = handler.execute(invocation).await?;
        // T2 settlement (complete_native_task -> validate_completion <= 512 KiB) must succeed!
        let settled = store
            .complete_native_task(&claim, &operation)?
            .context("T2 native task settled")?;
        assert!(matches!(settled.outcome, TaskOutcome::Failed { .. }));
        assert!(store.get_task(task_id)?.context("task")?.is_terminal());

        let receipt_bytes = store.cas.read_object(&settled.evidence_ref.digest)?;
        assert!(
            receipt_bytes.len() < 64 * 1024,
            "oversize receipt must stay far below 512 KiB T2 cap, got {} bytes",
            receipt_bytes.len()
        );
        let receipt: serde_json::Value = serde_json::from_slice(&receipt_bytes)?;
        assert_eq!(receipt["error"]["code"], "note_oversize");
        assert!(
            receipt["error"]["attempted_sections"]
                .as_array()
                .is_some_and(|a| a.len() <= MAX_RECEIPT_SECTIONS),
            "{receipt}"
        );
        let omitted = receipt["error"]["attempted_sections_omitted_count"]
            .as_u64()
            .unwrap_or(0);
        assert!(omitted >= 11_900, "expected omitted count >= 11900, got {omitted}");
        assert!(
            receipt["error"]["attempted_sections_omitted_bytes"]
                .as_u64()
                .unwrap_or(0)
                > 50_000
        );

        drop(handler);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }
}
