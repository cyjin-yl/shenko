//! SQLite migrations for Shenko store.
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};

// Only these exact, non-unique access paths are local to the reader. SQLite
// removes IF NOT EXISTS when it records their SQL in sqlite_schema.
pub(crate) const LOCAL_SEEKS: [&str; 16] = [
    "operations_uuid_op_hex ON operations(CASE WHEN json_valid(data) THEN replace(replace(replace(replace(lower(json_extract(data,'$.operation_id')),'urn:uuid:',''),'-',''),'{',''),'}','') END)",
    "operations_task_hex_key ON operations(CASE WHEN json_valid(data) THEN replace(replace(replace(replace(lower(json_extract(data,'$.task_id')),'urn:uuid:',''),'-',''),'{',''),'}','') END, CASE WHEN json_valid(data) THEN json_extract(data,'$.logical_key') END)",
    "attempts_uuid_att_hex ON attempts(CASE WHEN json_valid(data) THEN replace(replace(replace(replace(lower(json_extract(data,'$.attempt_id')),'urn:uuid:',''),'-',''),'{',''),'}','') END)",
    "attempts_uuid_op_hex ON attempts(CASE WHEN json_valid(data) THEN replace(replace(replace(replace(lower(json_extract(data,'$.operation_id')),'urn:uuid:',''),'-',''),'{',''),'}','') END)",
    "inbox_authority_bound ON inbox_events(agent_id,event_id)
        WHERE source IS 'commit-authority' AND json_extract(data,'$.payload.kind') IS 'authority.bound'",
    "operations_unresolved ON operations(json_extract(data,'$.contract_ref.plugin_id'),
        json_extract(data,'$.contract_ref.artifact_digest'))
        WHERE json_extract(data,'$.state') IN ('prepared','in_flight','reconciling')",
    // The attention policy queue cursor asks for MAX(rowid) of one agent; the
    // covering (agent_id, rowid) order turns that scan into one B-tree seek.
    "inbox_agent_rowid ON inbox_events(agent_id)",
    // 启动归档按未装配渠道和 rowid 分页，跳过控制日志和仍在线的渠道。
    "inbox_channel_source ON inbox_events(agent_id, source)
        WHERE kind IN ('message','media_priority')",
    // The step-end interrupt policy needs recent yields even from terminal tasks.
    "tasks_generation_yield ON tasks(json_extract(data,'$.agent_id'), updated_commit_seq DESC, task_id DESC)
        WHERE json_extract(data,'$.memos.native_generation_yield') IS NOT NULL",
    // A start looks for the open requests of steps whose input was chosen anew.
    "subject_steps_reselected ON subject_steps(step_id)
        WHERE state='retired' AND json_extract(data,'$.retry_reason_ref.codec.name')
            IN ('SubjectInferenceReselection','SubjectContextReselection')",
    // Retained control debts are a few rows among hundreds of thousands.
    "inbox_reconciliations ON inbox_events(agent_id)
        WHERE kind='system_event' AND source='commit-authority-reconciliation'",
    // The recent-reply hint, by the time that each row names: rows are not
    // always written in that order. An unreadable inbox row can still be kept.
    "subject_steps_started ON subject_steps(julianday(created_at))",
    "subject_intents_replies ON subject_intents(step_id) WHERE kind='publication'",
    "inbox_conversation_time ON inbox_events(agent_id, julianday(created_at))
        WHERE CASE WHEN json_valid(data) THEN json_type(data,'$.payload.reply_target') END='object'",
    // Channel messages that only the raw history kept, newest first.
    "session_conversation_time ON session_events(julianday(created_at))
        WHERE event_type='user' AND CASE WHEN json_valid(data) THEN json_type(data,'$.inbox_event.payload.reply_target') END='object'",
    // Interactive ingress yields only active unyielded model children; indexing
    // that exact slice keeps pre-step scans O(log N + page) regardless of history.
    "tasks_active_model_child ON tasks(created_at, task_id)
        WHERE json_extract(data,'$.kind')='model.child'
          AND json_extract(data,'$.memos.cognition_imported') IS NULL
          AND json_extract(data,'$.state.status') IN ('pending','running')
          AND json_extract(data,'$.memos.native_generation_yield') IS NULL",
];

pub fn run_migrations(conn: &Connection) -> Result<()> {
    crate::ledger::initialize_commit_log(conn)?;
    // Step 1 (v1): base schema, incl. the legacy `memory_entries` table.
    conn.execute_batch(SCHEMA_V1)?;
    // Rebuildable call enumeration index; no raw fact or archive schema changes.
    conn.execute_batch("CREATE INDEX IF NOT EXISTS idx_session_events_calls
        ON session_events(session_id, seq)
        WHERE event_type IN ('tool_call', 'tool_result');")?;
    // 加法迁移不改写已有历史；旧重复步会显式阻止迁移，不能静默选赢家。
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS ledger_identity (
            singleton INTEGER PRIMARY KEY CHECK(singleton=1), ledger_id TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_subject_committed_step
            ON subject_steps(branch_id, step_no) WHERE state='committed';
        -- The live timeline and the step list read one branch in commit order.
        CREATE INDEX IF NOT EXISTS idx_subject_steps_branch_commit
            ON subject_steps(branch_id, updated_commit_seq, step_no, step_id);
        CREATE TABLE IF NOT EXISTS subject_event_dispositions (
            branch_id TEXT NOT NULL,
            event_id TEXT NOT NULL,
            step_id TEXT NOT NULL REFERENCES subject_steps(step_id),
            disposition TEXT NOT NULL,
            commit_seq INTEGER NOT NULL,
            PRIMARY KEY (branch_id, event_id)
        );
        -- ACK mirrors and the S1 ancestor check look a disposition up by
        -- event alone; the primary key leads with branch_id.
        CREATE INDEX IF NOT EXISTS idx_subject_event_dispositions_event
            ON subject_event_dispositions(event_id);
        -- The pending-input page seeks live deferrals per lineage branch.
        CREATE INDEX IF NOT EXISTS idx_subject_event_dispositions_deferred
            ON subject_event_dispositions(branch_id, event_id)
            WHERE (disposition='\"deferred\"' OR CASE WHEN json_valid(disposition)
                THEN json_extract(disposition,'$.disposition') END='deferred');
    ",
    )?;

    // Step 2 (memory v2): intent persistence plus the columns that the
    // memory store append/search path needs. `memory_entries` predates this
    // step with a narrower shape, so we extend it additively instead of
    // recreating it (that would discard already persisted memories).
    conn.execute_batch(MEMORY_INTENTS_SCHEMA)?;
    // A missing binding row is meaningful: legacy locator-only intents cannot
    // be silently treated as if their full object identity were known.
    conn.execute_batch(MEMORY_INTENT_BINDINGS_SCHEMA)?;
    ensure_memory_columns(conn)?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_memory_scope ON memory_entries(scope, created_at_ms);",
    )?;

    // Versioned instance identity: additive, never rewrites rows.
    conn.execute_batch(crate::identity::IDENTITY_SCHEMA)?;

    // Configuration, owner claim and Playground business state
    // additive, own tables only. These rows are ordinary
    // ledger facts; nothing here rewrites an existing installation.
    crate::config::ensure_config_schema(conn)?;
    crate::artifacts::ensure_artifact_schema(conn)?;

    // Committed context windows: additive, own tables only.
    conn.execute_batch(crate::context_windows::CONTEXT_WINDOWS_SCHEMA)?;
    ensure_column(conn, "context_window_scopes", "profile_digest", "TEXT")?;
    // Local per-request context preparation accounting. Additive and separate
    // from immutable S0/S1 records; reopen reads the last admitted capacity.
    conn.execute_batch(crate::context_recompaction::CONTEXT_RECOMPACTION_SCHEMA)?;
    ensure_column(conn, "subject_context_recompactions", "history_cap", "INTEGER")?;
    ensure_column(conn, "subject_context_recompactions", "source_window", "TEXT")?;
    // Additive human-readable task title column preserving all existing task rows.
    ensure_column(conn, "tasks", "title", "TEXT")?;
    // Branch-journaled working notes: additive revision log.
    // Clearing is a revision, never a delete, so a reset stays recorded.
    conn.execute_batch(crate::context_notes::CONTEXT_NOTES_SCHEMA)?;

    // Subject raw input links: additive index over the raw
    // session events, never a second truth store.
    conn.execute_batch(crate::raw_session::RAW_SESSION_SCHEMA)?;
    // One raw fact can be selected by a fork's first step while retaining its
    // original selection. Migrate the old uniqueness index without touching
    // any row; the fork receipt and archive validator bind every such reuse.
    let unique_raw_link: bool = conn.query_row(
        "SELECT \"unique\" FROM pragma_index_list('subject_raw_inputs') WHERE name='idx_subject_raw_inputs_raw'",
        [], |row| row.get(0),
    )?;
    if unique_raw_link {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch("DROP INDEX idx_subject_raw_inputs_raw;
            CREATE INDEX idx_subject_raw_inputs_raw ON subject_raw_inputs(raw_event_id);")?;
        tx.commit()?;
    }

    // Raw-session FTS is a rebuildable projection, never another history
    // store. Committed rows remain readable through LIKE when FTS5 is absent.
    if let Err(e) = apply_session_event_fts(conn) {
        tracing::warn!(error = %e, "FTS5 unavailable; raw history search will use LIKE fallback");
    }

    // Step 3 (best effort): FTS5 index + sync triggers. FTS5 is optional in
    // the SQLite build; when it is missing, migrations must still succeed and
    // searches fall back to a LIKE scan.
    if let Err(e) = apply_memory_fts(conn) {
        tracing::warn!(error = %e, "FTS5 unavailable; memory search will use LIKE fallback");
    }
    conn.execute_batch(crate::intents::SCHEMA)?;
    for index in LOCAL_SEEKS {
        conn.execute_batch(&format!("CREATE INDEX IF NOT EXISTS {index}"))?;
    }
    // Dispatch evidence on an already-created subject_intents table (#248).
    ensure_column(
        conn,
        "subject_intents",
        "dispatch_attempted",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    // Preserve reliable refusal evidence from pre-#248 databases while leaving
    // capability-missing or ambiguous rows at 0 (unbound / unknown).
    conn.execute(
        "UPDATE subject_intents
            SET dispatch_attempted = 1
          WHERE state = 'blocked'
            AND dispatch_attempted = 0
            AND contract = ?1
            AND result_ref LIKE 'resource-share refused:%'",
        rusqlite::params![crate::intents::RESOURCE_SHARE_CONTRACT],
    )?;
    conn.execute(
        "UPDATE subject_intents
            SET dispatch_attempted = 2
          WHERE state = 'blocked'
            AND dispatch_attempted = 0
            AND contract = ?1
            AND (result_ref LIKE 'resource-share target revision changed:%'
                 OR result_ref LIKE 'resource-share intent has no typed preferences%'
                 OR result_ref LIKE 'resource-share payload identity or kind differs%')",
        rusqlite::params![crate::intents::RESOURCE_SHARE_CONTRACT],
    )?;
    conn.execute_batch(crate::capability::SCHEMA)?;
    // Step 4 (memory v3): open knowledge kinds separate from the operation
    // kind, provenance/applicability/confidence, supersession, Git knowledge
    // refs and the full request envelope.
    // This runs after the subject intent schema because the subject memory
    // migration reads subject_intents.
    ensure_memory_knowledge_columns(conn)?;
    ensure_memory_intent_envelope(conn)?;
    // The per-entry Git projection is gone; pages are the readable form.
    conn.execute_batch("DROP TABLE IF EXISTS memory_git_ack;")?;
    // Document-first memory surface (decision 0014): the subject's organized
    // Markdown documents, their durable change intents and receipts, the
    // rebuildable search index and the one-way legacy migration journal.
    // Additive: no entry, intent or projection row is rewritten, and a
    // migrated entry stays readable through its original interfaces.
    crate::memory_documents::ensure_memory_document_schema(conn)?;
    conn.execute_batch(crate::child::SCHEMA)?;
    conn.execute_batch(crate::runtime_boundary::SCHEMA)?;
    // Semantic waits (R143): additive, own tables only. The wait
    // history and its per step receipts are never rewritten by a migration.
    conn.execute_batch(crate::semantic_wait::SEMANTIC_WAIT_SCHEMA)?;
    // Cognition replication bookkeeping. It is local state, not
    // a replicated fact, so it never enters a snapshot fingerprint.
    conn.execute_batch(crate::cognition::COGNITION_SCHEMA)?;
    migrate_subject_intent_baselines(conn)?;
    // Cognitive atoms: one canonical content registry and one
    // append-only attitude ledger, plus the insert-only mapping that points
    // at a legacy row's original bytes. Additive: no existing table gains a
    // column and no historical row is rewritten or backfilled here.
    conn.execute_batch(crate::atoms::COGNITION_ATOMS_SCHEMA)?;
    // Continuous-media transcript ingress: additive raw
    // revision facts plus effective-observation links; rows are never
    // rewritten or backfilled by this step.
    conn.execute_batch(crate::media::MEDIA_SCHEMA)?;
    // Never invent an old receipt from a stream's latest-state commit. Older
    // incomplete media facts stay retained, and recovery admission rejects
    // missing original receipt/delivery bindings instead of acknowledging them.
    ensure_column(conn, "media_streams", "open_commit_ref", "TEXT")?;
    ensure_column(conn, "media_segment_revisions", "admitted_commit_ref", "TEXT")?;
    // Durable provider-quota state: snapshots, forecasts,
    // policies, decisions, the single-writer pacer and attempt ledger. All
    // writes happen inside the shared IMMEDIATE mutation line.
    conn.execute_batch(crate::quota::QUOTA_SCHEMA)?;
    // Local, rebuildable period evidence: the provider-terminal end of an
    // attempt (mirrored from its JSON for indexed reads) and the fixed-period
    // ends providers announced. Additive; the migration rewrites no row. It
    // records which attempts predate end recording; the store later gives
    // them only the ends their durable provider-terminal evidence proves.
    ensure_column(conn, "quota_attempts", "ended_by_ns", "INTEGER")?;
    conn.execute_batch(crate::quota::QUOTA_PERIOD_SCHEMA)?;
    // Durable browser input submission bindings. Additive,
    // never rewrites the original event or its admission fact.
    conn.execute_batch(crate::web_input::WEB_INPUT_SCHEMA)?;
    // Durable main-request receipts: the subject's own
    // generation arms an attempt before any wire send and records terminal
    // evidence independently of the caller. Additive, own table only.
    conn.execute_batch(crate::subject_request::SCHEMA)?;
    // Durable commitments the subject made about itself: the
    // obligations it is still carrying and its own attention decision.
    // Additive, own tables only.
    conn.execute_batch(crate::subject_state::SCHEMA)?;
    // Plugin-owned external message rules and their durable evaluation /
    // quarantine facts. Additive: originals stay in inbox_events and a rule
    // can be disabled or its quarantined events released without deletion.
    conn.execute_batch(crate::message_filter::SCHEMA)?;
    // Installation-local non-destructive archival of pending inbox backlog
    // belonging to unwired external channel adapters. Additive, own table only.
    conn.execute_batch(crate::inbox_archive::SCHEMA)?;
    // Requests without a result that the engine no longer runs. Additive, own
    // local table only.
    conn.execute_batch(crate::ended_inferences::SCHEMA)?;
    conn.execute_batch(crate::finished_calls::SCHEMA)?;
    conn.execute_batch(crate::known_reasoning::SCHEMA)?;
    conn.execute_batch(crate::obligation_free_decisions::SCHEMA)?;
    // Evidence-based forgetting (SPEC §51.7): append-only evidence and
    // receipt records plus the local deduplication key. Additive, own tables
    // only; the durable deletion tombstone uses the replicated
    // `retention_tombstones` table and no existing row or column is rewritten.
    conn.execute_batch(crate::forgetting::FORGETTING_SCHEMA)?;
    conn.execute_batch(crate::subject_branches::SCHEMA)?;
    // Durable reconciliation cases for unknown external effects (
    // X11). Additive, own table only: it records which immutable receipts a
    // reconciling operation already has and which explicit S1 decision (if
    // any) accepted the remaining uncertainty. No operation, attempt or
    // receipt row is rewritten by it.
    conn.execute_batch(crate::reconcile::SCHEMA)?;
    // Cognitive atoms: immutable content + append-only attitudes.
    conn.execute_batch(crate::atoms::COGNITION_ATOMS_SCHEMA)?;
    // Durable ordered public-text output parts. Append-only;
    // no row is ever updated or deleted by a migration.
    conn.execute_batch(crate::output_parts::OUTPUT_PARTS_SCHEMA)?;
    conn.execute_batch(crate::stream_packs::SCHEMA)?;
    // Refused receipt facts and the source-event scope lookup (SPEC X04,
    //). Additive, own table only: the index over the existing
    // receipts is not unique, because a store written before the admission
    // rule can already hold several receipts for one scope and no migration
    // may re-key or delete a durable receipt.
    conn.execute_batch(crate::receipt_admission::SCHEMA)?;
    // A pair can contradict several distinct incoming facts. Replace the
    // legacy pair-only uniqueness constraint without rewriting any conflict
    // row; receipt admission compares the preserved normalized facts.
    let unique_conflict_pair: bool = conn.query_row(
        "SELECT \"unique\" FROM pragma_index_list('evidence_receipt_conflicts') WHERE name='idx_evidence_conflicts_pair'",
        [], |row| row.get(0),
    )?;
    if unique_conflict_pair {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch("DROP INDEX IF EXISTS idx_evidence_conflicts_pair;
            CREATE INDEX idx_evidence_conflicts_pair
                ON evidence_receipt_conflicts(receipt_id, original_receipt_id);")?;
        tx.commit()?;
    }
    ensure_column(conn, "cognition_receipts", "updated", "INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(
        conn,
        "cognition_file_baselines",
        "state",
        "TEXT NOT NULL DEFAULT 'present'",
    )?;
    // Durable seat records and single-writer leases
    // additive, own tables only; location history is never rewritten.
    conn.execute_batch(crate::seat::SEAT_SCHEMA)?;
    // Durable stream journal: whole units and chunks of every
    // source-bound stream, journaled with their delivery identity.
    conn.execute_batch(crate::content_stream::CONTENT_STREAM_SCHEMA)?;
    // Aggregate domain schemas (research, seats v2, contacts, config and
    // playground artifacts, channels, media v2).
    // Every statement is CREATE TABLE/INDEX IF NOT EXISTS: the archive
    // schema is the sum of all domains, so the tables exist on every store
    // regardless of which module first asked for them.
    conn.execute_batch(AGGREGATE_DOMAIN_SCHEMA)?;
    // The attention queue cursor is the inbox rowid frontier captured when a
    // decision commits. It lets an expiry notice name exactly the inputs held
    // during that decision without rewriting or deleting any original.
    ensure_column(conn, "subject_attention_policies", "queue_cursor", "INTEGER")?;
    ensure_column(conn, "subject_attention_policies", "phase", "TEXT")?;
    ensure_column(conn, "subject_attention_policies", "tasks", "TEXT")?;
    ensure_column(conn, "subject_attention_policies", "penetration", "TEXT")?;
    conn.execute_batch(crate::activation::SCHEMA)?;
    conn.execute_batch(crate::cognitive_root::COGNITIVE_ROOT_SCHEMA)?;
    // Seat schema v1 → v2 cutover: ONE explicit step.
    //   * `seat_answer_decisions` v1 carried `UNIQUE(question_id)`, which
    //     forbids a second decision for the same question even when the
    //     earlier one ended `not_sent` — a refusal the remote provably
    //     never applied. v2 keeps the uniqueness rule in the admitting
    //     transaction and drops the table constraint; the rows are kept.
    //   * A stored v1 lease carries no writer epoch and no verified fence
    //     capability, so it was never a writer fence under the v2 contract.
    //     The cutover marks those leases explicitly as legacy non-writers in
    //     their stored document, so the fact is visible in the ledger
    //     instead of being re-derived from a serde default at every read.
    //     The lease is not *ended* here: ending it is a lease transition
    //     that belongs to a ledger commit (the first v2 acquisition
    //     displaces it), and a migration must not fabricate one.
    migrate_seat_v2(conn)?;
    // Durable fingerprint memo: the trigger-maintained row counter and the
    // per-option verified-fingerprint rows let an unchanged rebuild reuse
    // its closure fingerprint without re-reading the CAS. Additive own
    // tables and triggers; no existing row is rewritten.
    crate::cognition::fingerprint::install_stamp_schema(conn)?;
    Ok(())
}

/// The one explicit seat v1 → v2 cutover.
///
/// Both steps are format migrations of *local* seat bookkeeping: no seat
/// location history, no question fact and no decision fact is dropped. The
/// old decision rows are copied into the rebuilt table, and the legacy
/// leases keep their identity, their holder and their history — only their
/// writability ends, with the reason recorded.
fn migrate_seat_v2(conn: &Connection) -> Result<()> {
    // 1. Rebuild `seat_answer_decisions` without the v1 UNIQUE(question_id).
    let has_unique: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
          WHERE type='table' AND name='seat_answer_decisions' AND sql LIKE '%UNIQUE%'",
        [],
        |row| row.get(0),
    )?;
    if has_unique != 0 {
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE seat_answer_decisions_v2(
                 decision_id TEXT PRIMARY KEY,
                 question_id TEXT NOT NULL,
                 seat_id TEXT NOT NULL,
                 data TEXT NOT NULL,
                 updated_commit_seq INTEGER NOT NULL
             );
             INSERT INTO seat_answer_decisions_v2(decision_id,question_id,seat_id,data,updated_commit_seq)
                 SELECT decision_id,question_id,seat_id,data,updated_commit_seq FROM seat_answer_decisions;
             DROP TABLE seat_answer_decisions;
             ALTER TABLE seat_answer_decisions_v2 RENAME TO seat_answer_decisions;
             CREATE INDEX IF NOT EXISTS idx_seat_decisions_question
                 ON seat_answer_decisions(question_id, updated_commit_seq);
             COMMIT;",
        )?;
    }
    // 1b. Bring the stored decision documents to the v2 shape. A v1
    //     decision recorded the confirmation as a plain string; the v2
    //     document keeps that string and derives the state from it, so the
    //     original fact survives the migration unchanged.
    conn.execute_batch(
        "UPDATE seat_answer_decisions
            SET data = json_set(
                    data,
                    '$.schema_version', 2,
                    '$.state', CASE json_extract(data,'$.confirmation')
                        WHEN 'confirmed' THEN 'answered'
                        WHEN 'unconfirmed' THEN 'answer_unknown'
                        WHEN 'rejected' THEN 'rejected'
                        WHEN 'not_sent' THEN 'not_sent'
                        ELSE 'committed' END,
                    '$.transport', json_extract(data,'$.transport'),
                    '$.question_revision', COALESCE(json_extract(data,'$.question_revision'),0),
                    '$.expected_question_revision', COALESCE(json_extract(data,'$.expected_question_revision'),0),
                    '$.lease_epoch', COALESCE(json_extract(data,'$.lease_epoch'),0),
                    '$.fence_capability', COALESCE(json_extract(data,'$.fence_capability'),'')
                )
          WHERE json_extract(data,'$.schema_version') IS NULL OR json_extract(data,'$.schema_version') < 2;",
    )?;
    // 2. Mark the current v1 leases as legacy non-writers: they never
    //    carried a writer epoch or a verified fence capability.
    conn.execute_batch(
        "UPDATE seat_leases
            SET data=json_set(data,'$.schema_version',1,'$.legacy_writer',json('true'))
          WHERE state='current'
            AND COALESCE(json_extract(data,'$.lease_epoch'),0)=0;",
    )?;
    // 3. Widen the one-active-seat-per-location index. v1 keyed it on
    //    `$.location.pane_id`, which only tmux seats carry; managed RPC seats
    //    anchor on `$.location.remote_session_id` instead. The index is a
    //    backstop for the in-transaction claim check, which already uses the
    //    same COALESCE expression; rebuilding it on old stores re-keys every
    //    existing active seat under the widened rule. Rows that claim no
    //    location (SSH PTY) still yield a NULL key and stay excluded, and
    //    the in-transaction claim can never have admitted a conflicting pair,
    //    so the rebuild cannot fail on legitimately stored data.
    let index_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master
              WHERE type='index' AND name='idx_seat_active_location'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(sql) = index_sql {
        if !sql.contains("remote_session_id") {
            conn.execute_batch(
                "BEGIN;
                 DROP INDEX idx_seat_active_location;
                 CREATE UNIQUE INDEX idx_seat_active_location ON seat_records(
                     json_extract(data,'$.location.host'),
                     COALESCE(json_extract(data,'$.location.pane_id'),
                              json_extract(data,'$.location.remote_session_id'))
                 ) WHERE status='active';
                 COMMIT;",
            )?;
        }
    }
    Ok(())
}

/// Every domain's additive tables, applied unconditionally on open so the
/// archive's fact classes exist wherever the store does. The module that
/// owns a domain applies the same CREATE IF NOT EXISTS statements; running
/// them here too is idempotent and keeps open-order independent.
const AGGREGATE_DOMAIN_SCHEMA: &str = r#"
-- Research cognition (research.rs: epochs, candidates, intervention bank,
-- reminders, retention tombstones, archive moves).
CREATE TABLE IF NOT EXISTS research_epochs (
    epoch_id TEXT PRIMARY KEY,
    reset_request_id TEXT,
    lineage_id TEXT NOT NULL,
    epoch_no INTEGER NOT NULL,
    task_id TEXT,
    status TEXT NOT NULL,
    constraints_ref TEXT,
    budget_ref TEXT,
    effects_ref TEXT,
    environment_ref TEXT,
    best_candidate_id TEXT,
    brief_ref TEXT,
    reset_from_epoch TEXT,
    reset_reason TEXT,
    reset_receipt TEXT,
    created_at_ms INTEGER NOT NULL,
    frozen_at_ms INTEGER
);
CREATE INDEX IF NOT EXISTS research_epochs_lineage ON research_epochs(lineage_id, epoch_no);
CREATE UNIQUE INDEX IF NOT EXISTS research_epochs_reset_request ON research_epochs(reset_request_id)
    WHERE reset_request_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS research_candidates (
    candidate_id TEXT PRIMARY KEY,
    epoch_id TEXT NOT NULL,
    artifact_ref TEXT NOT NULL,
    score REAL,
    score_source TEXT,
    environment_ref TEXT,
    notes TEXT,
    frozen INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS research_candidates_epoch ON research_candidates(epoch_id, created_at_ms);
CREATE TABLE IF NOT EXISTS intervention_bank_entries (
    entry_id TEXT PRIMARY KEY,
    epoch_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    content TEXT NOT NULL,
    source_refs TEXT NOT NULL,
    scope TEXT NOT NULL,
    confidence REAL,
    base_revision INTEGER NOT NULL DEFAULT 0,
    supersedes TEXT,
    superseded_by TEXT,
    carried_from TEXT,
    tombstoned_at_ms INTEGER,
    created_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS intervention_bank_epoch ON intervention_bank_entries(epoch_id, kind, created_at_ms);
CREATE TABLE IF NOT EXISTS intervention_reminders (
    reminder_id TEXT PRIMARY KEY,
    epoch_id TEXT NOT NULL,
    lineage_id TEXT NOT NULL,
    decision TEXT NOT NULL,
    policy TEXT NOT NULL,
    policy_revision TEXT NOT NULL,
    content TEXT,
    provenance TEXT NOT NULL,
    relevance TEXT,
    scope TEXT NOT NULL,
    expires_at_ms INTEGER,
    transient INTEGER NOT NULL DEFAULT 1,
    bank_entry_ids TEXT NOT NULL,
    reason TEXT,
    created_at_ms INTEGER NOT NULL,
    used_step_id TEXT,
    used_at_ms INTEGER
);
CREATE INDEX IF NOT EXISTS intervention_reminders_epoch ON intervention_reminders(epoch_id, created_at_ms);
CREATE TABLE IF NOT EXISTS retention_tombstones (
    tombstone_id TEXT PRIMARY KEY,
    target_kind TEXT NOT NULL,
    target_id TEXT NOT NULL,
    scope TEXT NOT NULL,
    reason TEXT NOT NULL,
    effect_record TEXT NOT NULL,
    deleted_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS retention_tombstones_target ON retention_tombstones(target_kind, target_id);
-- A terminal subject step may retire its transient input-plan bytes after the
-- configured recovery window. The original step row and digest remain
-- immutable evidence; this additive row records the explicit lifecycle handoff.
CREATE TABLE IF NOT EXISTS subject_input_retirements (
    step_id TEXT PRIMARY KEY,
    branch_id TEXT NOT NULL,
    digest TEXT NOT NULL,
    retired_at_seq INTEGER NOT NULL,
    reason TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_subject_input_retirements_digest
    ON subject_input_retirements(digest);
CREATE TABLE IF NOT EXISTS archive_moves (
    archive_id TEXT PRIMARY KEY,
    source_ref TEXT NOT NULL,
    target_provider TEXT NOT NULL,
    target_namespace TEXT NOT NULL,
    target_locator TEXT NOT NULL,
    manifest_ref TEXT NOT NULL,
    object_count INTEGER NOT NULL,
    total_bytes INTEGER NOT NULL,
    hash_verified INTEGER NOT NULL,
    readback_verified INTEGER NOT NULL,
    local_released INTEGER NOT NULL DEFAULT 0,
    local_release_note TEXT,
    created_at_ms INTEGER NOT NULL
);
-- Durable seat questions and answer decisions (seat.rs docs/specs/remote-seats.md#spec-41-11).
CREATE TABLE IF NOT EXISTS seat_questions(
    question_id TEXT PRIMARY KEY,
    seat_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    state TEXT NOT NULL,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_seat_questions_seat
    ON seat_questions(seat_id, updated_commit_seq);
CREATE INDEX IF NOT EXISTS idx_seat_questions_task
    ON seat_questions(task_id, updated_commit_seq);
CREATE TABLE IF NOT EXISTS seat_answer_decisions(
    decision_id TEXT PRIMARY KEY,
    question_id TEXT NOT NULL,
    seat_id TEXT NOT NULL,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_seat_decisions_question
    ON seat_answer_decisions(question_id, updated_commit_seq);
-- Contacts person model (contacts.rs): claim revisions, merge/split events,
-- admin grants and Life voiceprint ranks.
CREATE TABLE IF NOT EXISTS person_claims (
    claim_id TEXT PRIMARY KEY,
    slot_id TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    person_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    claim_key TEXT NOT NULL,
    revision INTEGER NOT NULL,
    payload_json TEXT NOT NULL,
    provenance_json TEXT NOT NULL,
    confidence_json TEXT NOT NULL,
    state TEXT NOT NULL,
    scope_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    commit_seq INTEGER NOT NULL,
    UNIQUE(slot_id, revision)
);
CREATE INDEX IF NOT EXISTS idx_person_claims_person
    ON person_claims(agent_id, person_id);
CREATE INDEX IF NOT EXISTS idx_person_claims_slot
    ON person_claims(agent_id, slot_id);
CREATE INDEX IF NOT EXISTS idx_person_claims_kind_key
    ON person_claims(agent_id, kind, claim_key);
CREATE TABLE IF NOT EXISTS person_identity_events (
    event_id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    source_person_id TEXT NOT NULL,
    target_person_id TEXT NOT NULL,
    moved_slot_ids_json TEXT NOT NULL,
    returned_slot_ids_json TEXT NOT NULL,
    reason TEXT,
    provenance_json TEXT NOT NULL,
    occurred_at_ms INTEGER NOT NULL,
    commit_seq INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_person_identity_events_agent
    ON person_identity_events(agent_id, occurred_at_ms, commit_seq);
CREATE INDEX IF NOT EXISTS idx_person_identity_events_person
    ON person_identity_events(agent_id, source_person_id, target_person_id);
CREATE TABLE IF NOT EXISTS admin_facts (
    agent_id TEXT NOT NULL,
    subject_kind TEXT NOT NULL,
    subject_key TEXT NOT NULL,
    granted INTEGER NOT NULL,
    granted_by TEXT NOT NULL,
    reason TEXT,
    updated_at_ms INTEGER NOT NULL,
    commit_seq INTEGER NOT NULL,
    PRIMARY KEY (agent_id, subject_kind, subject_key)
);
CREATE TABLE IF NOT EXISTS life_voiceprint_ranks (
    agent_id TEXT NOT NULL,
    recording_scope TEXT NOT NULL,
    rank_id TEXT NOT NULL,
    model_revision TEXT NOT NULL,
    cluster_id TEXT,
    confirmed_identity TEXT,
    data TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    commit_seq INTEGER NOT NULL,
    PRIMARY KEY (agent_id, recording_scope, rank_id, model_revision)
);
CREATE INDEX IF NOT EXISTS idx_life_ranks_rank
    ON life_voiceprint_ranks(agent_id, rank_id, model_revision);
-- Owner grants, config entries/changes/adoptions (config.rs). The
-- credential digest table owner_admin_tokens stays local and is never
-- replicated.
CREATE TABLE IF NOT EXISTS owner_grants (
    installation_id TEXT PRIMARY KEY,
    grant_id TEXT NOT NULL,
    claim_id TEXT NOT NULL,
    record_revision INTEGER NOT NULL DEFAULT 0,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE TABLE IF NOT EXISTS owner_admin_tokens (
    installation_id TEXT PRIMARY KEY,
    token_hash TEXT NOT NULL,
    issued_at TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE TABLE IF NOT EXISTS config_entries (
    namespace TEXT NOT NULL,
    logical_key TEXT NOT NULL,
    desired_revision INTEGER NOT NULL,
    record_revision INTEGER NOT NULL DEFAULT 0,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (namespace, logical_key)
);
CREATE TABLE IF NOT EXISTS config_changes (
    change_id TEXT PRIMARY KEY,
    origin_identity TEXT NOT NULL,
    logical_key TEXT NOT NULL,
    namespace TEXT NOT NULL,
    record_revision INTEGER NOT NULL DEFAULT 0,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_config_changes_origin
    ON config_changes(origin_identity, logical_key);
CREATE TABLE IF NOT EXISTS config_adoptions (
    namespace TEXT NOT NULL,
    logical_key TEXT NOT NULL,
    consumer_id TEXT NOT NULL,
    adopted_revision INTEGER NOT NULL,
    record_revision INTEGER NOT NULL DEFAULT 0,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (namespace, logical_key, consumer_id)
);
-- Playground artifact records, manifests and runtime instances
-- (artifacts.rs).
CREATE TABLE IF NOT EXISTS artifact_records (
    artifact_id TEXT PRIMARY KEY,
    subject_id TEXT NOT NULL,
    lifecycle TEXT NOT NULL,
    state_revision TEXT NOT NULL,
    record_revision INTEGER NOT NULL DEFAULT 0,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_artifact_records_subject ON artifact_records(subject_id);
CREATE TABLE IF NOT EXISTS artifact_manifests (
    artifact_id TEXT NOT NULL,
    version_digest TEXT NOT NULL,
    record_revision INTEGER NOT NULL DEFAULT 0,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (artifact_id, version_digest)
);
CREATE TABLE IF NOT EXISTS artifact_runtime_instances (
    instance_id TEXT PRIMARY KEY,
    artifact_id TEXT NOT NULL,
    state TEXT NOT NULL,
    record_revision INTEGER NOT NULL DEFAULT 0,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_artifact_runtime_artifact
    ON artifact_runtime_instances(artifact_id, state);
-- Channel runtime facts and record migrations (channel.rs).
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
-- Recording control and priority inputs (media.rs v2): the latest-state
-- recording projection plus its immutable control notices.
CREATE TABLE IF NOT EXISTS media_recordings (
    stream_key TEXT NOT NULL REFERENCES media_streams(stream_key),
    recording_id TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    state TEXT NOT NULL,
    started_at_ms INTEGER NOT NULL,
    stopped_at_ms INTEGER,
    scope_json TEXT NOT NULL,
    start_control_id TEXT NOT NULL,
    stop_control_id TEXT,
    reason TEXT,
    event_id TEXT NOT NULL,
    admitted_at_ms INTEGER NOT NULL,
    admitted_commit_ref TEXT NOT NULL,
    commit_seq INTEGER NOT NULL,
    PRIMARY KEY (stream_key, recording_id)
);
CREATE INDEX IF NOT EXISTS idx_media_recordings_event
    ON media_recordings(event_id);
CREATE TABLE IF NOT EXISTS media_recording_controls (
    stream_key TEXT NOT NULL REFERENCES media_streams(stream_key),
    control_id TEXT NOT NULL,
    recording_id TEXT NOT NULL,
    action TEXT NOT NULL,
    state TEXT NOT NULL,
    data TEXT NOT NULL,
    event_id TEXT NOT NULL,
    admitted_at_ms INTEGER NOT NULL,
    admitted_commit_ref TEXT NOT NULL,
    commit_seq INTEGER NOT NULL,
    PRIMARY KEY (stream_key, control_id)
);
CREATE INDEX IF NOT EXISTS idx_media_recording_controls_event
    ON media_recording_controls(event_id);
CREATE TABLE IF NOT EXISTS media_priority_inputs (
    stream_key TEXT NOT NULL REFERENCES media_streams(stream_key),
    priority_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    text TEXT,
    occurred_at_ms INTEGER,
    audio_json TEXT,
    reason TEXT,
    data TEXT NOT NULL,
    event_id TEXT NOT NULL,
    admitted_at_ms INTEGER NOT NULL,
    admitted_commit_ref TEXT NOT NULL,
    commit_seq INTEGER NOT NULL,
    PRIMARY KEY (stream_key, priority_id)
);
CREATE INDEX IF NOT EXISTS idx_media_priority_event
    ON media_priority_inputs(event_id);
-- Provider quota events (quota.rs): every event names the fact it
-- describes, and it is written in the same transaction as that fact.
CREATE TABLE IF NOT EXISTS quota_events (
    event_id TEXT PRIMARY KEY,
    provider_id TEXT NOT NULL,
    account_scope_ref TEXT NOT NULL,
    kind TEXT NOT NULL,
    data TEXT NOT NULL,
    commit_seq INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_quota_events_scope ON quota_events(account_scope_ref, commit_seq);
-- The subject's own durable request attempts (subject_request.rs): the row
-- is armed BEFORE any wire send, the broker's send boundary flips it to
-- dispatched exactly once, and the terminal provider evidence ends it.
CREATE TABLE IF NOT EXISTS subject_request_attempts (
    request_id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    step_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    send_id TEXT,
    state TEXT NOT NULL,
    input_plan_ref TEXT NOT NULL,
    payload_digest TEXT NOT NULL,
    provider_binding_digest TEXT NOT NULL,
    data TEXT NOT NULL,
    created_commit_seq INTEGER NOT NULL,
    updated_commit_seq INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_subject_request_step
    ON subject_request_attempts(agent_id, step_id);
-- The subject's obligations and its own attention decisions
-- (subject_state.rs): an obligation stays open until a later committed
-- step completes or cancels it.
CREATE TABLE IF NOT EXISTS subject_obligations(
 obligation_id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, step_id TEXT NOT NULL,
 origin_event_id TEXT, description TEXT NOT NULL, depends_on_task_id TEXT,
 resume_condition TEXT NOT NULL, due_at TEXT, state TEXT NOT NULL,
 decision_ref TEXT NOT NULL, created_seq INTEGER NOT NULL, updated_seq INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS subject_obligations_open
 ON subject_obligations(agent_id,state,created_seq,obligation_id);
CREATE TABLE IF NOT EXISTS subject_attention_policies(
 intent_id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, step_id TEXT NOT NULL,
 state TEXT NOT NULL, sources TEXT NOT NULL, reason TEXT NOT NULL,
 review_after TEXT, decision_ref TEXT NOT NULL, queue_cursor INTEGER,
 phase TEXT, tasks TEXT, penetration TEXT,
 created_seq INTEGER NOT NULL, updated_seq INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS subject_attention_agent
 ON subject_attention_policies(agent_id,created_seq,intent_id);
-- Withdrawn browser input (web_input.rs): the withdrawal of one admitted
-- submission, with the durable event identity that cancelled it.
CREATE TABLE IF NOT EXISTS web_input_withdrawals (
    agent_id TEXT NOT NULL,
    submission_id TEXT NOT NULL,
    cancel_id TEXT NOT NULL,
    event_id TEXT NOT NULL,
    result TEXT NOT NULL,
    commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (agent_id, submission_id, cancel_id)
);
CREATE INDEX IF NOT EXISTS idx_web_withdrawals_event
    ON web_input_withdrawals(event_id);
"#;

/// Add memory-v2 columns to an existing `memory_entries` table.
/// SQLite has no `ADD COLUMN IF NOT EXISTS`, so each column is checked first.
fn ensure_memory_columns(conn: &Connection) -> Result<()> {
    ensure_column(conn, "memory_entries", "source_ref", "TEXT")?;
    ensure_column(
        conn,
        "memory_entries",
        "scope",
        "TEXT NOT NULL DEFAULT 'personal'",
    )?;
    ensure_column(
        conn,
        "memory_entries",
        "record_revision",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        conn,
        "memory_entries",
        "created_at_ms",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(conn, "memory_entries", "updated_commit_seq", "INTEGER")?;

    // Backfill millisecond timestamps for rows written by the older schema.
    conn.execute_batch(
        "UPDATE memory_entries
            SET created_at_ms = CAST(strftime('%s', created_at) AS INTEGER) * 1000
          WHERE created_at_ms = 0 AND created_at IS NOT NULL;",
    )?;
    Ok(())
}

/// Memory-v3 entry columns: supersession, confidence and Git knowledge refs
/// (ArchMemory). Additive; the operation kind moves to the intent row.
fn ensure_memory_knowledge_columns(conn: &Connection) -> Result<()> {
    ensure_column(conn, "memory_entries", "confidence", "REAL")?;
    ensure_column(conn, "memory_entries", "superseded_by", "TEXT")?;
    ensure_column(conn, "memory_entries", "supersedes", "TEXT")?;
    ensure_column(conn, "memory_entries", "git_commit", "TEXT")?;
    ensure_column(conn, "memory_entries", "git_path", "TEXT")?;
    // Unify operation kind and knowledge kind without losing facts: the
    // operation stays on the memory_intents row that produced the entry, and
    // the entry's knowledge kind becomes the open "note" vocabulary.
    conn.execute_batch(
        "UPDATE memory_entries SET kind='note' WHERE kind IN ('save','correct','recall','forget');",
    )?;
    Ok(())
}

/// Memory-v3 intent envelope: the request's knowledge kind, applicability,
/// confidence, base revision, idempotency identity, provenance and the
/// supersession target (ArchMemory). Additive.
fn ensure_memory_intent_envelope(conn: &Connection) -> Result<()> {
    ensure_column(conn, "memory_intents", "knowledge_kind", "TEXT NOT NULL DEFAULT 'note'")?;
    ensure_column(conn, "memory_intents", "applicability", "TEXT")?;
    ensure_column(conn, "memory_intents", "confidence", "REAL")?;
    ensure_column(conn, "memory_intents", "base_revision", "INTEGER")?;
    ensure_column(conn, "memory_intents", "idempotency_key", "TEXT")?;
    ensure_column(conn, "memory_intents", "sources", "TEXT NOT NULL DEFAULT '[]'")?;
    ensure_column(conn, "memory_intents", "supersedes_entry_id", "TEXT")?;
    // Subject-owned memory facts recorded the knowledge kind 'note' in the
    // operation column; the operation is 'save' and the knowledge kind stays
    // 'note'. A missing binding sidecar is that representation's intentional
    // shape, never a corruption signal.
    conn.execute_batch(
        "UPDATE memory_intents SET kind='save', knowledge_kind='note'
          WHERE kind='note' AND intent_id IN
                (SELECT intent_id FROM subject_intents WHERE kind='memory');",
    )?;
    Ok(())
}

pub(crate) fn ensure_column(
    conn: &Connection,
    table: &str,
    column: &str,
    decl: &str,
) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !columns.iter().any(|c| c == column) {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl};"))?;
    }
    Ok(())
}

/// Create the FTS5 index and its sync triggers, rebuilding when the index is
/// new or fails its external-content integrity check against `memory_entries`.
///
/// CJK limitation (honest note): the `unicode61` tokenizer splits on
/// non-alphanumeric characters, and a run of Han characters with no spaces is
/// a single token. A Chinese substring such as "深刻" therefore does not match
/// the FTS token for "我的深刻记忆"; `search_memory` routes CJK queries to the
/// LIKE path below, which matches substrings and is exercised by the tests.
fn apply_memory_fts(conn: &Connection) -> Result<()> {
    apply_fts_index(conn, &MEMORY_FTS_INDEX)
}

fn apply_session_event_fts(conn: &Connection) -> Result<()> {
    apply_fts_index(conn, &SESSION_EVENT_FTS_INDEX)
}

struct FtsIndex {
    table: &'static str,
    content_table: &'static str,
    schema: &'static str,
    triggers: [&'static str; 3],
}

const MEMORY_FTS_INDEX: FtsIndex = FtsIndex {
    table: "memory_entries_fts",
    content_table: "memory_entries",
    schema: FTS_SCHEMA,
    triggers: ["memory_entries_ai", "memory_entries_ad", "memory_entries_au"],
};

const SESSION_EVENT_FTS_INDEX: FtsIndex = FtsIndex {
    table: "session_events_fts",
    content_table: "session_events",
    schema: SESSION_EVENT_FTS_SCHEMA,
    triggers: [
        "session_events_fts_ai",
        "session_events_fts_ad",
        "session_events_fts_au",
    ],
};

/// Bump whenever the FTS schema, tokenizer or sync-trigger contract changes so
/// existing stores pay one full verification for the new layout.
const FTS_INDEX_STATE_VERSION: i64 = 1;

/// Local reconciliation marker, never replicated or part of a ledger
/// fingerprint. An absent row means the index has not been verified by this
/// build yet, so the expensive integrity check still runs once on upgrade.
const FTS_INDEX_STATE_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS fts_index_state (
    index_name TEXT PRIMARY KEY,
    verified_version INTEGER NOT NULL
);
"#;

/// Create the FTS5 index and its sync triggers, rebuilding when the index is
/// new or fails its external-content integrity check against the content
/// table.
///
/// A full `integrity-check` walks the whole index/content table, so doing it
/// on every open stalls startup on large databases. Instead, record a
/// verified version after a successful check or rebuild, and skip the check on
/// later opens only when the marker is current, all sync triggers still exist,
/// and the highest indexed rowid matches the content table's highest rowid.
/// Any mismatch, a missing marker (first migration after an upgrade), or a
/// missing trigger falls back to the full check and rebuilds if stale.
fn apply_fts_index(conn: &Connection, index: &FtsIndex) -> Result<()> {
    let existed: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
        [index.table],
        |r| r.get(0),
    )?;
    conn.execute_batch(FTS_INDEX_STATE_SCHEMA)?;
    // Check before CREATE TRIGGER hides a gap in synchronization. In-place
    // updates can leave both the verified version and the rowid tail intact.
    if existed != 0 && fts_index_verified(conn, index)? {
        return Ok(());
    }

    // Commit restored triggers and the new verification together. An interrupted
    // repair must never leave the old marker paired with restored triggers.
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(index.schema)?;
    if existed == 0 || fts_index_is_stale(&tx, index.table) {
        rebuild_fts_index(&tx, index.table)?;
    }
    mark_fts_index_verified(&tx, index.table)?;
    tx.commit()?;
    Ok(())
}

fn rebuild_fts_index(conn: &Connection, table: &str) -> Result<()> {
    conn.execute_batch(&format!(
        "INSERT INTO {table}({table}) VALUES('rebuild');"
    ))?;
    Ok(())
}

fn mark_fts_index_verified(conn: &Connection, table: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO fts_index_state(index_name, verified_version) VALUES (?1, ?2)
         ON CONFLICT(index_name) DO UPDATE SET verified_version=excluded.verified_version",
        rusqlite::params![table, FTS_INDEX_STATE_VERSION],
    )?;
    Ok(())
}

/// Cheap per-open preconditions for skipping the full FTS integrity check.
fn fts_index_verified(conn: &Connection, index: &FtsIndex) -> Result<bool> {
    let verified_version: Option<i64> = conn
        .query_row(
            "SELECT verified_version FROM fts_index_state WHERE index_name=?1",
            [index.table],
            |r| r.get(0),
        )
        .optional()?;
    if verified_version != Some(FTS_INDEX_STATE_VERSION) {
        return Ok(false);
    }
    if !fts_sync_triggers_present(conn, index)? {
        return Ok(false);
    }
    Ok(fts_tail_in_sync(conn, index))
}

fn fts_sync_triggers_present(conn: &Connection, index: &FtsIndex) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master
          WHERE type='trigger' AND tbl_name=?1 AND name IN (?2, ?3, ?4)",
        rusqlite::params![
            index.content_table,
            index.triggers[0],
            index.triggers[1],
            index.triggers[2]
        ],
        |r| r.get(0),
    )?;
    Ok(count == index.triggers.len() as i64)
}

/// O(log n) tail check: FTS5 keeps one `_docsize` row per indexed content
/// rowid, so a crash or out-of-band write that left the index behind the
/// content table shows up as a highest-rowid mismatch. Errors (for example a
/// missing shadow table) fall back to the full check instead of skipping it.
fn fts_tail_in_sync(conn: &Connection, index: &FtsIndex) -> bool {
    let content_max: i64 = conn
        .query_row(
            &format!("SELECT coalesce(max(rowid), 0) FROM {}", index.content_table),
            [],
            |r| r.get(0),
        )
        .unwrap_or(-1);
    let index_max: i64 = conn
        .query_row(
            &format!("SELECT coalesce(max(id), 0) FROM {}_docsize", index.table),
            [],
            |r| r.get(0),
        )
        .unwrap_or(-2);
    content_max >= 0 && content_max == index_max
}

/// Ask FTS5 to compare an index with its external content table.
/// The `rank` argument `1` selects the external-content consistency check; it
/// fails when the index is missing rows the content table has (or vice versa).
fn fts_index_is_stale(conn: &Connection, table: &str) -> bool {
    conn.execute(
        &format!("INSERT INTO {table}({table}, rank) VALUES('integrity-check', 1)"),
        [],
    )
    .is_err()
}

const SCHEMA_V1: &str = r#"
-- `version` has no unique constraint in installed databases, so `OR IGNORE`
-- never ignored and every open appended rows. Existing duplicates stay.
CREATE TABLE IF NOT EXISTS schema_version (
    version INTEGER NOT NULL,
    applied_at TEXT NOT NULL DEFAULT (datetime('now'))
);

INSERT INTO schema_version (version)
    SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM schema_version WHERE version = 1);

CREATE TABLE IF NOT EXISTS tasks (
    task_id TEXT PRIMARY KEY,
    record_revision INTEGER NOT NULL DEFAULT 0,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS operations (
    operation_id TEXT PRIMARY KEY,
    record_revision INTEGER NOT NULL DEFAULT 0,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS attempts (
    attempt_id TEXT PRIMARY KEY,
    operation_id TEXT NOT NULL,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS evidence_receipts (
    receipt_id TEXT PRIMARY KEY,
    operation_id TEXT,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

-- The live reader polls the newest evidence revision per publication.
CREATE INDEX IF NOT EXISTS idx_evidence_operation_revision ON evidence_receipts(operation_id, updated_commit_seq);
DROP INDEX IF EXISTS idx_evidence_operation;
CREATE INDEX IF NOT EXISTS idx_operations_name ON operations(json_extract(data,'$.operation_name'));

CREATE TABLE IF NOT EXISTS agent_profiles (
    agent_id TEXT PRIMARY KEY,
    data TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS raw_sessions (
    session_id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    started_at TEXT NOT NULL,
    ended_at TEXT,
    data TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS session_events (
    event_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES raw_sessions(session_id),
    seq INTEGER NOT NULL,
    event_type TEXT NOT NULL,
    role TEXT NOT NULL,
    data TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    UNIQUE (session_id, seq)
);

CREATE TABLE IF NOT EXISTS memory_entries (
    entry_id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    content TEXT NOT NULL,
    source TEXT,
    applicability TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    deleted INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_memory_agent ON memory_entries(agent_id, deleted);
CREATE INDEX IF NOT EXISTS idx_memory_kind ON memory_entries(kind);
CREATE INDEX IF NOT EXISTS idx_session_events_session ON session_events(session_id, seq);
CREATE INDEX IF NOT EXISTS idx_tasks_state ON tasks(task_id);
CREATE INDEX IF NOT EXISTS idx_ops_task ON operations(operation_id);
-- Idempotency (task_id, logical_key) lookups run on every armed operation,
-- once inside the arming write transaction; per-task operation counts and the
-- UI's once-per-second trajectory revision filter by agent. Without these each
-- scanned and JSON-parsed tables that only grow with the daemon's history.
CREATE INDEX IF NOT EXISTS idx_operations_task_key ON operations(
    json_extract(data,'$.task_id'), json_extract(data,'$.logical_key'));
CREATE INDEX IF NOT EXISTS idx_attempts_operation ON attempts(operation_id);
CREATE INDEX IF NOT EXISTS idx_tasks_agent_revision ON tasks(
    json_extract(data,'$.agent_id'), updated_commit_seq);
CREATE INDEX IF NOT EXISTS idx_tasks_agent_created ON tasks(
    json_extract(data,'$.agent_id'), created_at, task_id);
CREATE INDEX IF NOT EXISTS idx_raw_sessions_agent ON raw_sessions(agent_id, session_id);
CREATE INDEX IF NOT EXISTS idx_session_events_user ON session_events(session_id)
    WHERE event_type='user';

CREATE TABLE IF NOT EXISTS subject_branch_heads (
    agent_id TEXT PRIMARY KEY,
    branch_id TEXT NOT NULL,
    committed_step_no INTEGER NOT NULL DEFAULT 0,
    committed_step_id TEXT,
    next_step_id TEXT NOT NULL,
    mode TEXT NOT NULL DEFAULT 'active',
    record_revision INTEGER NOT NULL DEFAULT 0,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS subject_steps (
    step_id TEXT PRIMARY KEY,
    branch_id TEXT NOT NULL,
    step_no INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'planned',
    record_revision INTEGER NOT NULL DEFAULT 0,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS subject_genesis (
    genesis_id TEXT PRIMARY KEY,
    subject_id TEXT NOT NULL UNIQUE,
    bootstrap_id TEXT NOT NULL,
    data TEXT NOT NULL,
    created_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS bootstrap_records (
    bootstrap_id TEXT PRIMARY KEY,
    installation_id TEXT NOT NULL,
    subject_id TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'preparing',
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS inbox_events (
    event_id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    source TEXT NOT NULL,
    consumed INTEGER NOT NULL DEFAULT 0,
    data TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_inbox_agent ON inbox_events(agent_id, consumed, created_at);
-- Input a step can still select. Control-log facts are never selected and are
-- most of the table. The WHERE must stay implied by PENDING_INBOX_ELIGIBLE.
CREATE INDEX IF NOT EXISTS inbox_selectable ON inbox_events(agent_id, event_id)
    WHERE consumed=0 AND (kind<>'system_event' OR source<>'commit-authority');
-- 同一主体的有效渠道原件按隐式 rowid 排列，实时订阅只读末行。
CREATE INDEX IF NOT EXISTS idx_channel_inbox_arrivals ON inbox_events(agent_id)
    WHERE kind IN ('message','media_priority') AND json_type(data,'$.payload.reply_target')='object';
"#;

/// Memory-v2 tables: durable intent queue and supporting indexes.
/// Never contains FTS statements, so this step always succeeds.
const MEMORY_INTENTS_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS memory_intents (
    intent_id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    scope TEXT NOT NULL DEFAULT 'personal',
    content TEXT NOT NULL DEFAULT '',
    content_ref TEXT,
    entry_id TEXT,
    state TEXT NOT NULL DEFAULT 'accepted',
    reason TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_memory_intents_state ON memory_intents(state, created_at_ms);

INSERT INTO schema_version (version)
    SELECT 2 WHERE NOT EXISTS (SELECT 1 FROM schema_version WHERE version = 2);
"#;

/// Exact object-reference identity for newly admitted library memory intents.
/// Rows are additive; old locator-only history is preserved without backfill.
const MEMORY_INTENT_BINDINGS_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS memory_intent_bindings (
    intent_id TEXT PRIMARY KEY,
    data TEXT NOT NULL
);
"#;

/// FTS5 index over memory content. Creation is best-effort: some SQLite builds
/// (and the bundled feature in some configurations) omit FTS5.
const FTS_SCHEMA: &str = r#"
CREATE VIRTUAL TABLE IF NOT EXISTS memory_entries_fts USING fts5(
    content,
    content='memory_entries',
    content_rowid='rowid',
    tokenize='unicode61'
);
CREATE TRIGGER IF NOT EXISTS memory_entries_ai AFTER INSERT ON memory_entries BEGIN
    INSERT INTO memory_entries_fts(rowid, content) VALUES (new.rowid, new.content);
END;
CREATE TRIGGER IF NOT EXISTS memory_entries_ad AFTER DELETE ON memory_entries BEGIN
    INSERT INTO memory_entries_fts(memory_entries_fts, rowid, content)
        VALUES ('delete', old.rowid, old.content);
END;
CREATE TRIGGER IF NOT EXISTS memory_entries_au AFTER UPDATE ON memory_entries BEGIN
    INSERT INTO memory_entries_fts(memory_entries_fts, rowid, content)
        VALUES ('delete', old.rowid, old.content);
    INSERT INTO memory_entries_fts(rowid, content) VALUES (new.rowid, new.content);
END;
"#;

/// The raw payload is indexed verbatim. Search results always join back to
/// session_events and retain its session, seq, identity and original data.
const SESSION_EVENT_FTS_SCHEMA: &str = r#"
CREATE VIRTUAL TABLE IF NOT EXISTS session_events_fts USING fts5(
    data,
    content='session_events',
    content_rowid='rowid',
    tokenize='unicode61'
);
CREATE TRIGGER IF NOT EXISTS session_events_fts_ai AFTER INSERT ON session_events BEGIN
    INSERT INTO session_events_fts(rowid, data) VALUES (new.rowid, new.data);
END;
CREATE TRIGGER IF NOT EXISTS session_events_fts_ad AFTER DELETE ON session_events BEGIN
    INSERT INTO session_events_fts(session_events_fts, rowid, data)
        VALUES ('delete', old.rowid, old.data);
END;
CREATE TRIGGER IF NOT EXISTS session_events_fts_au AFTER UPDATE ON session_events BEGIN
    INSERT INTO session_events_fts(session_events_fts, rowid, data)
        VALUES ('delete', old.rowid, old.data);
    INSERT INTO session_events_fts(rowid, data) VALUES (new.rowid, new.data);
END;
"#;

/// Extend persisted 12-column `subject_intents` replication baselines in
/// `cognition_baselines` with the inferred `dispatch_attempted` column so
/// upgraded receivers match their migrated live rows without false conflicts.
fn migrate_subject_intent_baselines(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT peer_id, entity_key, row_values
           FROM cognition_baselines
          WHERE table_name = 'subject_intents'",
    )?;
    let updates: Vec<(String, String, String)> = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .filter_map(|row| row.ok())
        .filter_map(|(peer_id, entity_key, raw)| {
            let mut values: Vec<(String, Option<String>)> = serde_json::from_str(&raw).ok()?;
            if crate::cognition::rows::normalize_legacy_subject_intent_values(&mut values) {
                let updated = serde_json::to_string(&values).ok()?;
                Some((peer_id, entity_key, updated))
            } else {
                None
            }
        })
        .collect();
    drop(stmt);
    if updates.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    for (peer_id, entity_key, updated) in updates {
        tx.execute(
            "UPDATE cognition_baselines
                SET row_values = ?1
              WHERE peer_id = ?2
                AND table_name = 'subject_intents'
                AND entity_key = ?3",
            rusqlite::params![updated, peer_id, entity_key],
        )?;
    }
    tx.commit()?;
    Ok(())
}
