//! Shenko persistent store — SQLite WAL
//! One mutation line, one current writer incarnation per local ledger.
//! Configures: journal_mode=WAL, synchronous=FULL, foreign_keys=ON
pub mod migrations;
pub mod store;
#[cfg(feature = "test-support")]
pub mod test_support;
pub mod authority;
/// Wall-time observations of Store work and of the subject phases that drive
/// it. Diagnostics only: bounded, non-durable, and free when disabled.
pub mod timing;
mod control_recovery;
mod control_transition;
mod dispatch_transition;
mod arming_transition;
mod claim_transition;
mod native_transition;
mod native_facts;
mod native_evidence;
mod native_evidence_closure;
mod native_evidence_successor;
pub use native_evidence::NativeEvidenceSealDebt;
mod native_evidence_delivery;
pub use native_evidence_delivery::{NativeEvidenceDeliveryOutcome, NativeEvidenceDeliveryRecord, NativeEvidenceDeliveryState};
pub use control_recovery::{ControlRecoveryOutcome, PreparedStepDebt, PreparedStepRecovery, CONTROL_RECONCILIATION_SOURCE};
/// Exact identification of the transient S1 seal-window conflict, and its
/// canonical constructor. Consumers retrying a durable ResultRecorded S1
/// commit match on this instead of Conflict text.
pub use control_transition::{is_s1_snapshot_conflict, s1_snapshot_conflict};
mod control_predecessor;
pub use control_predecessor::ControlPredecessorEvidence;
pub mod activation;
pub mod local_model_health;
mod local_installation;
pub use local_installation::{
    HomeInstallationBinding, LocalInstallationProvisioning, LOCAL_HOME_CODEC, LOCAL_HOME_NAMESPACE,
};
pub mod cas;
mod cas_delta;
mod object_upkeep;
pub use object_upkeep::ObjectUpkeepReport;
/// Eager content-addressed-store dedup keyed on logical event identity.
mod dedup;
pub mod sealed_json;
/// Shared-CAS roots, publication leases and retained owner exclusions.
pub mod roots;
pub mod ledger;
pub mod memory;
pub mod memory_documents;
pub mod memory_sections;
pub mod research;
pub mod identity;
pub mod session_events;
pub mod context_windows;
mod context_correction;
mod context_recompaction;
pub use context_recompaction::ContextRecompactionBoundary;
pub mod context_notes;
pub mod raw_session;
pub mod cognition;
pub mod atoms;
/// Evidence-based forgetting (SPEC §51.7): durable evidence, decision
/// receipts, retention exceptions and bounded CAS publication release.
pub mod forgetting;
pub mod cognition_archive;
pub mod contacts;
pub mod recovery_sources;
pub mod retained_objects;
pub use retained_objects::{RetainedObjectSnapshot, RetentionLimits};
mod object_gc;
mod object_references;
mod predecessor_memo;
mod history_read_ahead;
pub use object_gc::{ObjectGcPolicy, ObjectGcReport};
pub mod semantic_wait;
pub mod seat;
pub mod runtime_boundary;
pub mod web_attachment;
pub use web_attachment::attached_files;
pub mod web_input;
pub mod subject_request;
pub mod subject_state;
pub mod subject_branches;
pub use subject_branches::SubjectBranchFork;
pub mod cognitive_root;
/// Durable reconciliation cases for unknown external effects — X11.
pub mod reconcile;
/// Cognitive atoms: content registration, attitudes, reason pointers.
pub use reconcile::{ReceiptDiagnostic, ReconciliationDocketEntry, REASON_EFFECT_UNKNOWN};pub use subject_request::{
    RejectedInputConstraint, SubjectRequestAttempt, SubjectRequestState, SubjectRequestTerminal,
};
pub mod output_parts;
mod stream_packs;
pub mod config;
pub mod artifacts;
/// Unified DB-backed subject home store (`home.sqlite3`) shared by WASI `/home`
/// and host plugins.
pub mod home_store;

pub use store::*;
pub use home_store::{
    HOME_DB_FILENAME, HomeDb, HomeFileEntry, HomeFileKind, HomeSyncReport,
    is_secret_excluded_path,
};
pub use activation::*;
pub use cas::*;
pub use roots::*;
pub use ledger::*;
pub use memory::*;
pub use memory_documents::*;
pub use memory_sections::{find_word, note_text, MemorySection, MemorySectionHit};
pub use research::*;
pub use session_events::*;
pub use context_windows::*;
pub use context_notes::*;
pub use raw_session::*;
pub use cognition::*;
pub use atoms::*;
pub use cognition_archive::*;
pub use contacts::*;
pub use semantic_wait::*;
pub use seat::*;
pub use config::*;
pub use artifacts::*;

pub mod external;
pub use external::InboxAdmission;

/// Receipt admission identity and source-event dedup — SPEC X04.
pub mod receipt_admission;
pub use receipt_admission::{ConflictIdentity, EvidenceReceiptConflict};

pub mod child;
pub use child::{NativeResultCursor, NativeResultPage, NativeTaskClaim, TaskCancellation};
pub mod message_filter;
pub mod inbox_archive;
pub mod ended_inferences;
pub mod finished_calls;
pub mod known_reasoning;
mod obligation_free_decisions;
pub use inbox_archive::{
    ARCHIVED_UNWIRED_CHANNEL_REASON, ArchivedUnwiredInboxEvent, ArchivedUnwiredSourceSummary,
    DEFAULT_ARCHIVE_BATCH_SIZE, RESERVED_INTERNAL_INBOX_SOURCES, UnwiredChannelArchiveReport,
};
mod model_child_budget;
pub use model_child_budget::{ModelChildBudgetExceeded, ModelChildBudgetUsage, child_tool_task_id, derived_id};

mod input_disposition;
pub mod intents;
pub mod capability;

/// Channel publication facts, the shared channel operation ledger and the
/// explicit publication-target migration.
pub mod channel;
pub use channel::{ArmedPublication, ChannelFact, NewChannelFact};

pub mod media;
pub mod quota;

/// Durable plugin-root lifecycle: prepared → published → attached → retired,
/// with append-only phase admissions and restart recovery.
pub mod plugin_lifecycle;

/// Durable source-bound content stream journal.
pub mod content_stream;
pub mod runtime_hygiene;
pub mod trajectory;
pub mod history_inspect;
pub use runtime_hygiene::{
    ActiveBackgroundTask, ActiveBackgroundTasksSummary, OutboundPublicationRecord,
    OutboundPublicationStatus, OutboundPublicationSummary,
};
pub use content_stream::{
    CONTENT_CHUNK_MAX_BYTES, CONTENT_FLUSH_MAX_MILLIS, CONTENT_WHOLE_MAX_BYTES,
    ContentStreamBatcher, ContentStreamRecord, ContentStreamUnit, provider_stream_id,
};

pub use native_transition::{
    LEGACY_NATIVE_FAILED_REASON, MAX_NATIVE_FAILED_REASON_CHARS, extract_native_failure_summary,
};
pub use raw_session::NativeToolReceiptLookup;

mod native_tools;
