//! Main store
use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::info;

use shenko_types::commit::{CommitReceipt, CommitRef, DurabilityProfile, UpdatedEntity};
use shenko_types::error::ShenkoError;
use shenko_types::ids::EntityId;
use shenko_types::ids::{BranchId, ControllerEpoch, RecordRevision};
use shenko_types::object::{Digest, ObjectRef};
use shenko_types::store::{StoreCapabilities, WriteBatch};
use shenko_types::task::{TaskOwner, TaskRecord};
use shenko_types::subject::{
    SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState,
};

use crate::cas::ContentStore;
use crate::ledger::Ledger;
use crate::semantic_wait::WaitClock;

/// The nearest deferral of one event on the subject's lineage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorDeferral {
    pub event_id: EntityId,
    /// Step number of the step that deferred it, when the row carries one.
    pub step_no: Option<u64>,
    /// The reason written with the deferral.
    pub reason: Option<String>,
}

/// Existing ledger/subject authority, projected without initialization,
/// migrations, CAS setup, or recovery writes.
#[derive(Debug, PartialEq, Eq)]
pub struct InstallationBinding {
    pub ledger_id: EntityId,
    pub subject: Option<SubjectBinding>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SubjectBinding {
    pub agent_id: EntityId,
    pub branch_id: EntityId,
    pub origin_proof: Digest,
}

pub struct Store {
    pub ledger: Arc<Ledger>,
    pub(crate) document_reservation: Option<(Arc<shenko_types::installation::InstallationPermit>, StorePublication)>,
    pub cas: Arc<ContentStore>,
    pub capabilities: StoreCapabilities,
    /// A separate SQLite admission transaction orders complete file/Git/row
    /// import publication across handles without holding the ledger write lock.
    pub(crate) cognition_import_gate: Mutex<Connection>,
    /// Clock bookkeeping of the semantic waits. The high water
    /// mark of a wait lives here for the lifetime of this handle; the durable
    /// part is the observation mark stored with the wait record itself.
    pub(crate) semantic_wait_clock: Mutex<WaitClock>,
    /// Process-local count of runtime-error journal writes that failed before
    /// commit. A journal write must never take down the failing path, so a
    /// dropped entry survives only as this count; later committed entries
    /// carry the cumulative value.
    pub(crate) error_journal_dropped: AtomicU64,
    /// The last cognition fingerprint and what it covered. Process-local:
    /// a new handle recomputes once.
    pub(crate) cognition_fingerprint_memo: Mutex<Vec<crate::cognition::FingerprintMemo>>,
    /// Database file this handle opened; read-only snapshot readers open it.
    pub(crate) db_path: PathBuf,
    pub(crate) private_history: bool,
    /// A WAL reader for whole-store snapshot reads, opened on first use. It
    /// keeps full-table reads off `ledger.conn`, which every writer shares.
    pub(crate) snapshot_reader: Mutex<Option<Connection>>,
    /// Reasoning found in past answers, shared with the read views of this store.
    pub(crate) reasoning_memo: Arc<Mutex<crate::known_reasoning::ReasoningMemo>>,
    /// The searchable passages of memory, shared with the read views.
    pub(crate) section_index: Arc<Mutex<crate::memory_sections::SectionIndex>>,
    /// Set on a read view: the ledger that takes local rows found by its reads.
    pub(crate) writer: Option<std::sync::Weak<Ledger>>,
    pub(crate) fork_bounds: Mutex<std::collections::HashMap<EntityId, crate::subject_branches::ForkBounds>>,
    /// What the latest projected history depends on.
    pub(crate) history_bindings: Mutex<Option<crate::raw_session::HistoryBindings>>,
}

/// Acquire before any enclosing installation/Node/SQLite reservation, and
/// retain through the last open/migration callback borrowing that reservation.
/// Clones retain the original lock description; they never acquire another lease.
/// The private fields couple the real shared lease to the exact CAS handle.
#[derive(Clone)]
pub struct StorePublication {
    cas: Arc<ContentStore>,
    identity: shenko_types::installation::InstallationDomain,
    lease: Arc<crate::roots::CasWriteLease>,
}

impl StorePublication {
    pub fn acquire(cas_dir: PathBuf) -> Result<Self> {
        let cas = Arc::new(ContentStore::new(cas_dir)?);
        let identity = shenko_types::installation::InstallationDomain::open(&cas.base().canonicalize()?)?;
        let lease = crate::roots::CasWriteLease::acquire(cas.base())?;
        let publication = Self { cas, identity, lease: Arc::new(lease) };
        publication.validate_cas(publication.cas.base())?;
        Ok(publication)
    }

    /// Retain the original lock description across delayed archive work.
    /// Validation and Arc cloning never reacquire beneath a physical permit.
    pub(crate) fn retain_cas(&self, cas: &ContentStore) -> Result<Arc<crate::roots::CasWriteLease>> {
        self.validate_cas(cas.base())?;
        Ok(Arc::clone(&self.lease))
    }

    /// Validate an existing CAS without taking another lease, creating a
    /// directory/lock file, or entering Store initialization. Canonicalizing
    /// admits symlink aliases; physical identity also admits mount aliases.
    /// Call before any side effect when a borrowed owner accompanies a path.
    pub fn validate_cas(&self, cas_dir: &Path) -> Result<()> {
        let other = shenko_types::installation::InstallationDomain::open(&cas_dir.canonicalize()?)?;
        self.identity.validate_same_root(&other)
            .context("CAS publication capability belongs to another physical content store")
    }
}

/// Write domain facts in the genesis transaction. Failure rolls back the
/// genesis, root task, head and first step together. Return the additional
/// entity count; extensions must not rewrite those four store-owned facts.
pub trait GenesisExtension {
    fn extend_genesis(
        &self,
        store: &Store,
        tx: &rusqlite::Transaction<'_>,
        root_commit: CommitRef,
    ) -> Result<u32, ShenkoError>;
}

impl Store {
    /// Inspect an existing database only. Failure (including a missing or old
    /// database) leaves its original bytes and installation state untouched.
    pub fn inspect_installation_binding(db_path: &Path) -> Result<InstallationBinding> {
        Self::inspect_database(db_path, read_installation_binding)
    }

    /// Run a read against the same private, stable tuple used for identity
    /// inspection. Domain readers never open or migrate the live database.
    pub(crate) fn inspect_database<T>(
        db_path: &Path,
        read: impl Fn(&Connection) -> Result<T>,
    ) -> Result<T> {
        let metadata = std::fs::symlink_metadata(db_path)?;
        ensure!(metadata.is_file(), "installation database must be a regular file");
        // A read-only open on the live tuple is not side-effect free: when a
        // WAL database has a live -wal but no -shm, SQLite creates/initializes
        // the shared-memory file on the original path. `immutable=1` is no
        // answer either — it silently ignores uncheckpointed WAL content, so
        // the binding could be read from stale bytes. The only zero-touch
        // view is a private copy: copy the main db plus its journal/WAL
        // sidecars into a temp dir and let the staged copy recover.
        //
        // Per-member signatures captured before and after each copy keep the
        // snapshot consistent against a live writer: if main and WAL are
        // unchanged across the whole window, no checkpoint could have torn
        // the staged main between reads. A database that keeps changing under
        // inspection is reported unstable instead of silently admitting an
        // inconsistent snapshot.
        const ATTEMPTS: usize = 4;
        let mut last_error: Option<anyhow::Error> = None;
        for _ in 0..ATTEMPTS {
            match inspect_database_once(db_path, &read) {
                Ok(binding) => return Ok(binding),
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            anyhow::anyhow!("installation database kept changing during inspection")
        }))
    }

    /// Use exactly the same identity projection for a live Store and a
    /// read-only CLI admission; neither path infers an identity from paths.
    pub fn installation_binding(&self) -> Result<InstallationBinding> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction()?;
        let binding = read_installation_binding(&tx)?;
        ensure!(binding.ledger_id == self.ledger.ledger_id(), "ledger identity changed");
        tx.commit()?;
        Ok(binding)
    }

    /// The identity recorded in the database file that is at `db_path` now.
    /// This handle already owns the WAL files of its own database, so another
    /// read-only connection there changes nothing on disk and sees committed
    /// state, however large or busy the database is. Only the database of
    /// another slot needs the private copy.
    pub fn installation_binding_at(&self, db_path: &Path) -> Result<InstallationBinding> {
        if !self.capabilities.wal_mode || self.db_path.canonicalize()? != db_path.canonicalize()? {
            return Self::inspect_installation_binding(db_path);
        }
        let mut conn = self.open_reader()?;
        let tx = conn.transaction()?;
        let binding = read_installation_binding(&tx)?;
        tx.commit()?;
        Ok(binding)
    }

    pub fn open(db_path: PathBuf, cas_dir: PathBuf) -> Result<Self> {
        let publication = StorePublication::acquire(cas_dir)?;
        let cas_dir = publication.cas.base().to_owned();
        let domain = shenko_types::installation::InstallationDomain::for_store(&db_path, &cas_dir)?;
        let permit = domain.as_ref().map(|domain| domain.acquire()).transpose()?;
        Self::open_under(db_path, &publication, permit.as_ref())
    }

    /// Schema, ledger identity and migration writes borrow the same physical
    /// reservation as an enclosing slot copy/cutover. The caller acquires the
    /// publication capability BEFORE that reservation, retaining both through
    /// all source/target opens and the enclosing durable settlement.
    pub fn open_under(db_path: PathBuf, publication: &StorePublication,
        permit: Option<&shenko_types::installation::InstallationPermit>) -> Result<Self> {
        publication.lease.validate_cas(publication.cas.base())?;
        let cas_dir = publication.cas.base().to_owned();
        let domain = shenko_types::installation::InstallationDomain::for_store(&db_path, &cas_dir)?;
        if let Some(domain) = &domain {
            permit.ok_or_else(|| anyhow::anyhow!("installed Store open requires a physical permit"))?.validate(domain)?;
        }
        let mut conn = Connection::open(&db_path)?;
        crate::timing::observe_statements(&mut conn);
        configure_sqlite(&conn)?;
        crate::contacts::register_profile_slot(&conn)?;

        // Run migrations
        initialize_schema(&conn)?;
        crate::stream_packs::pack_backlog(&mut conn)?;
        return_free_space(&conn)?;

        let sqlite_version: String = conn.query_row("SELECT sqlite_version()", [], |r| r.get(0))?;
        let journal_mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        let synchronous: i64 = conn.query_row("PRAGMA synchronous", [], |r| r.get(0))?;

        // FTS5 detection
        let fts5: bool = conn
            .query_row(
                "SELECT count(*) FROM pragma_compile_options WHERE compile_options='ENABLE_FTS5'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;

        let incarnation = EntityId::new();
        let capabilities = StoreCapabilities {
            sqlite_version,
            wal_mode: journal_mode.to_lowercase() == "wal",
            fts5_available: fts5,
            synchronous: synchronous.to_string(),
            journal_mode,
            incarnation,
            durability_profile: DurabilityProfile::PowerLossLocal,
        };

        info!(
            fts5 = capabilities.fts5_available,
            wal = capabilities.wal_mode,
            sqlite = %capabilities.sqlite_version,
            "store opened"
        );

        let conn = Arc::new(Mutex::new(conn));
        let installation = domain.map(|domain| (domain, db_path.clone(), cas_dir.clone()));
        let ledger = Arc::new(Ledger::new(Arc::clone(&conn), incarnation, cas_dir.clone(), installation)?);
        let cas = Arc::clone(&publication.cas);
        let mut import_lock_path = db_path.as_os_str().to_os_string();
        import_lock_path.push(".cognition-import.sqlite");
        let cognition_import_gate = Connection::open(PathBuf::from(import_lock_path))?;
        cognition_import_gate.execute_batch(
            "CREATE TABLE IF NOT EXISTS import_gate(singleton INTEGER PRIMARY KEY);",
        )?;

        let store = Self {
            document_reservation: None,
            ledger,
            cas,
            capabilities,
            cognition_import_gate: Mutex::new(cognition_import_gate),
            semantic_wait_clock: Mutex::new(WaitClock::new()),
            error_journal_dropped: AtomicU64::new(0),
            cognition_fingerprint_memo: Mutex::new(Vec::new()),
            db_path: db_path.clone(),
            private_history: false,
            snapshot_reader: Mutex::new(None),
            writer: None,
            reasoning_memo: Arc::default(),
            section_index: Arc::default(),
            fork_bounds: Mutex::new(Default::default()),
            history_bindings: Mutex::new(None),
        };
        // Explicit migration of the sealed publication targets. It never
        // aborts the open: a record that cannot be converted stays
        // unreadable and the subject keeps running.
        if let Err(error) = crate::channel::migrate_publication_targets_under(&store, publication, permit) {
            tracing::warn!(error = %error, "publication target migration did not complete");
        }
        store.recover_legacy_successor_identity_under(publication, permit)?;
        Ok(store)
    }

    /// A handle for display reads with a connection of its own. Every writer
    /// shares `ledger.conn` and can hold it for seconds; in WAL mode a second
    /// connection reads the last committed state meanwhile. The view refuses
    /// every mutation; local rows that can be rebuilt go to the writer. A database that no second connection can share is
    /// returned unchanged.
    pub fn read_view(self: &Arc<Self>) -> Arc<Self> {
        let path = self.db_path.as_os_str();
        if path.is_empty() || path == ":memory:" || !self.capabilities.wal_mode { return Arc::clone(self); }
        self.view_from_reader(false).unwrap_or_else(|error| {
            tracing::warn!(%error, "no separate read connection; display reads share the writer's");
            Arc::clone(self)
        })
    }

    fn view_from_reader(&self, private_history: bool) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            document_reservation: None,
            ledger: Arc::new(self.ledger.read_view(self.open_reader()?)),
            writer: Some(self.writer.clone().unwrap_or_else(|| Arc::downgrade(&self.ledger))),
            private_history,
            cas: Arc::clone(&self.cas),
            capabilities: self.capabilities.clone(),
            cognition_import_gate: Mutex::new(Connection::open_in_memory()?),
            semantic_wait_clock: Mutex::new(WaitClock::new()),
            error_journal_dropped: AtomicU64::new(0),
            cognition_fingerprint_memo: Mutex::new(Vec::new()),
            db_path: self.db_path.clone(),
            snapshot_reader: Mutex::new(None),
            reasoning_memo: Arc::clone(&self.reasoning_memo),
            section_index: Arc::clone(&self.section_index),
            fork_bounds: Mutex::new(Default::default()),
            history_bindings: Mutex::new(None),
        }))
    }

    /// 长扫描独占只读连接。进度回调随连接释放，绝不装在共享写者上。
    pub fn cancellable_history_view(self: &Arc<Self>, cancelled: impl Fn() -> bool + Send + 'static)
        -> Result<Arc<Self>>
    {
        let path = self.db_path.as_os_str();
        // 匿名库无法从另一个连接打开，只在历史条目边界协作取消。
        if path.is_empty() || path == ":memory:" { return Ok(Arc::clone(self)); }
        let view = self.view_from_reader(true)?;
        {
            let conn = view.ledger.conn.lock();
            conn.busy_timeout(std::time::Duration::from_secs(1))?;
            conn.progress_handler(2000, Some(cancelled));
            let id: String = conn.query_row(
                "SELECT ledger_id FROM ledger_identity WHERE singleton=1", [], |row| row.get(0),
            )?;
            ensure!(id == self.ledger.ledger_id().to_string(), "history reader ledger identity changed");
        }
        Ok(view)
    }

    /// Open another read-only connection to this database.
    pub(crate) fn open_reader(&self) -> Result<Connection> {
        let mut conn = Connection::open_with_flags(&self.db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        crate::timing::observe_statements(&mut conn);
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        crate::contacts::register_profile_slot(&conn)?;
        Ok(conn)
    }

    /// Physical exclusion only. The caller must still perform the original
    /// invocation/T1 checks before moving it into a writer; this value itself
    /// grants no effect or primary authority.
    pub fn acquire_installation_permit(&self) -> Result<Option<shenko_types::installation::InstallationPermit>, ShenkoError> {
        self.ledger.acquire_installation(true)
    }

    pub fn acquire_installation_maintenance_permit(&self) -> Result<Option<shenko_types::installation::InstallationPermit>, ShenkoError> {
        self.ledger.acquire_installation(false)
    }

    pub fn validate_installation_permit(&self, permit: &shenko_types::installation::InstallationPermit) -> Result<(), ShenkoError> {
        self.ledger.check_selected_installation(permit)
    }

    /// Journal writes dropped before commit in this process.
    pub fn error_journal_dropped(&self) -> u64 {
        self.error_journal_dropped.load(Ordering::Relaxed)
    }

    pub fn commit(&self, batch: WriteBatch) -> Result<CommitReceipt, ShenkoError> {
        // Hold the shared CAS lease across sealing and durable publication.
        // Deduplicated objects keep their old mtime, so age cannot exclude GC.
        let _write_lease = crate::roots::CasWriteLease::acquire(self.cas.base())
            .map_err(|error| ShenkoError::storage(format!("CAS write lease: {error}")))?;
        // the object exists before the commit that references it.
        // Seal every raw object the batch carries FIRST, then admit the facts.
        // A left-behind sealed object is an orphan (harmless, content
        // addressed); a committed fact referencing a missing object is not.
        let mut sealed_objects = Vec::with_capacity(batch.raw_objects.len());
        for raw in &batch.raw_objects {
            sealed_objects.push(
                self.cas
                    .seal_object(
                        raw.data.as_ref(),
                        &raw.media_type,
                        &raw.namespace,
                        &raw.codec_name,
                        raw.codec_major,
                    )?
                    .object,
            );
        }
        // E1 closure: every receipt's object references must already resolve
        // in CAS — sealed just above or by an earlier commit. A batch that
        // would admit a dangling evidence reference is rejected whole.
        let missing = batch
            .evidence_upserts
            .iter()
            .flat_map(|ev| {
                [Some(&ev.raw_ref), ev.normalized_ref.as_ref()]
                    .into_iter()
                    .flatten()
            })
            .filter(|object| !self.cas.object_exists(&object.digest))
            .count();
        if missing > 0 {
            return Err(ShenkoError::ObjectClosureIncomplete {
                missing_count: missing,
            });
        }
        let mut receipt = self.ledger.commit(batch)?;
        receipt.sealed_objects = sealed_objects;
        Ok(receipt)
    }

    pub fn capabilities(&self) -> &StoreCapabilities {
        &self.capabilities
    }

    /// 同笔创建出生记录、head、root task 与第一步；提交引用由真实事务赋值。
    /// The root task is the subject's own root task identity: the head binds
    /// to it and the row is inserted in the same transaction, so the launch
    /// binding is atomic with genesis (launch binding).
    pub fn initialize_genesis(
        &self,
        genesis: &SubjectGenesis,
        head: &SubjectBranchHead,
        first_step: &SubjectStep,
        root_task: &TaskRecord,
    ) -> Result<CommitReceipt, ShenkoError> {
        self.initialize_genesis_with(genesis, head, first_step, root_task, None)
    }

    /// Genesis with a tx-scoped extension seam: upgrade/handoff activation
    /// writes its typed rows inside the same genesis transaction. The
    /// extension MUST NOT insert the root task, the head or the first step;
    /// the store owns those identities.
    pub fn initialize_genesis_with(
        &self,
        genesis: &SubjectGenesis,
        head: &SubjectBranchHead,
        first_step: &SubjectStep,
        root_task: &TaskRecord,
        extension: Option<&dyn GenesisExtension>,
    ) -> Result<CommitReceipt, ShenkoError> {
        self.ledger.with_mutation(
            || self.try_initialize_genesis(genesis, head, first_step, root_task, extension),
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    fn try_initialize_genesis(
        &self,
        genesis: &SubjectGenesis,
        head: &SubjectBranchHead,
        first_step: &SubjectStep,
        root_task: &TaskRecord,
        extension: Option<&dyn GenesisExtension>,
    ) -> Result<CommitReceipt, ShenkoError> {
        if genesis.subject_id != head.agent_id
            || head.genesis_ref.genesis_id != genesis.genesis_id
            || head.genesis_ref.ledger_id != self.ledger.ledger_id()
            || head.committed_step_no != 0
            || head.committed_step_id.is_some()
            || head.record_revision != RecordRevision(0)
            || head.mode != SubjectMode::Active
            || head.subject_root_task_id != root_task.task_id
            || root_task.agent_id != genesis.subject_id
            || root_task.owner != (TaskOwner::Task { id: root_task.task_id })
            || root_task.record_revision != RecordRevision(0)
            || first_step.state != SubjectStepState::Planned
            || first_step.record_revision != RecordRevision(0)
        {
            return Err(ShenkoError::conflict("invalid genesis/head/first step"));
        }
        validate_step_binding(head, first_step)?;
        let mut conn = self.ledger.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_error)?;
        let seq = self.ledger.allocate_seq(&tx)?;
        let commit_ref = CommitRef::new(self.ledger.ledger_id(), seq);
        let mut genesis = genesis.clone();
        let mut head = head.clone();
        let mut first_step = first_step.clone();
        genesis.created_commit = commit_ref;
        head.committed_at = commit_ref;
        first_step.expected_parent_commit = commit_ref;
        tx.execute(
            "INSERT INTO subject_genesis (genesis_id, subject_id, bootstrap_id, data, created_commit_seq) VALUES (?1,?2,?3,?4,?5)",
            params![genesis.genesis_id.to_string(), genesis.subject_id.to_string(), genesis.bootstrap_id.to_string(), serde_json::to_string(&genesis)?, seq.0 as i64],
        ).map_err(storage_error)?;
        tx.execute(
            "INSERT INTO subject_branch_heads (agent_id, branch_id, committed_step_no, committed_step_id, next_step_id, mode, record_revision, data, updated_commit_seq) VALUES (?1,?2,0,NULL,?3,'active',0,?4,?5)",
            params![head.agent_id.to_string(), head.branch_id.0.to_string(), head.next_step_id.to_string(), serde_json::to_string(&head)?, seq.0 as i64],
        ).map_err(storage_error)?;
        tx.execute(
            "INSERT INTO tasks(task_id,record_revision,data,updated_commit_seq) VALUES(?1,?2,?3,?4)",
            params![root_task.task_id.to_string(), root_task.record_revision.0 as i64, serde_json::to_string(root_task)?, seq.0 as i64],
        ).map_err(storage_error)?;
        insert_step(&tx, &first_step, seq.0)?;
        let extension_entities = match extension {
            Some(extension) => extension.extend_genesis(self, &tx, commit_ref)?,
            None => 0,
        };
        self.record_subject_commit(&tx, commit_ref, 4 + i64::from(extension_entities))?;
        tx.commit().map_err(storage_error)?;
        Ok(self.subject_receipt(
            commit_ref,
            vec![
                UpdatedEntity {
                    entity_id: genesis.genesis_id,
                    record_revision: RecordRevision(0),
                },
                UpdatedEntity {
                    entity_id: head.agent_id,
                    record_revision: head.record_revision,
                },
                UpdatedEntity {
                    entity_id: first_step.step_id,
                    record_revision: first_step.record_revision,
                },
                UpdatedEntity {
                    entity_id: root_task.task_id,
                    record_revision: root_task.record_revision,
                },
            ],
        ))
    }

    /// Fences the subject head for a handoff/activation cutover: the head
    /// moves to `Handoff` mode with epoch+1 and a durable reason reference,
    /// CAS on `record_revision` and `next_step_id` so a concurrent step
    /// commit or a second handoff loses the race. Callers resume with
    /// `resume_subject`.
    ///
    /// The head is normally **paused** at the hand-over boundary, so this
    /// accepts an active or paused controller. An already fenced (`handoff`)
    /// writer is refused: fencing it again would advance the epoch of a copy
    /// that has no authority left.
    pub fn fence_head_for_handoff(
        &self,
        head: &SubjectBranchHead,
        expected_revision: RecordRevision,
        reason_ref: &ObjectRef,
    ) -> Result<SubjectBranchHead, ShenkoError> {
        let publication = StorePublication::acquire(self.cas.base().to_owned()).map_err(storage_error)?;
        self.fence_head_for_handoff_under(head, expected_revision, reason_ref, &publication, None)
    }

    pub fn fence_head_for_handoff_under(&self, head: &SubjectBranchHead,
        expected_revision: RecordRevision, reason_ref: &ObjectRef,
        publication: &StorePublication, permit: Option<&shenko_types::installation::InstallationPermit>)
        -> Result<SubjectBranchHead, ShenkoError> {
        let custody = publication.retain_cas(&self.cas).map_err(storage_error)?;
        self.ledger.with_maintenance_mutation_owned_under(custody.as_ref(), permit,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_error)?;
                let fresh = checked_head_mode(&tx, head, false)?;
                if !matches!(fresh.mode, SubjectMode::Active | SubjectMode::Paused) {
                    return Err(ShenkoError::conflict(
                        "branch head is not a fenceable controller",
                    ));
                }
                let mut fenced = fresh.clone();
                fenced.mode = SubjectMode::Handoff;
                fenced.controller_epoch = ControllerEpoch(fresh.controller_epoch.0.checked_add(1)
                    .ok_or_else(|| ShenkoError::conflict("controller epoch exhausted"))?);
                fenced.mode_reason_ref = Some(reason_ref.clone());
                fenced.record_revision = RecordRevision(fresh.record_revision.0 + 1);
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit_ref = CommitRef::new(self.ledger.ledger_id(), seq);
                // `committed_at` names the last committed step, which the
                // planned step is bound to; the fence is not a step and keeps
                // it. The planned step moves to the new epoch with its head
                // (as an activation successor does), so the fenced copy stays
                // a readable, consistent record instead of an unloadable one.
                let raw_step: String = tx
                    .query_row(
                        "SELECT data FROM subject_steps WHERE step_id=?1",
                        [fresh.next_step_id.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(storage_error)?;
                let mut step: SubjectStep = serde_json::from_str(&raw_step)?;
                validate_step_binding(&fresh, &step)?;
                step.controller_epoch = fenced.controller_epoch;
                step.record_revision = step.record_revision.next();
                tx.execute(
                    "UPDATE subject_steps SET record_revision=?2, data=?3, updated_commit_seq=?4 WHERE step_id=?1",
                    params![
                        step.step_id.to_string(),
                        step.record_revision.0 as i64,
                        serde_json::to_string(&step)?,
                        seq.0 as i64,
                    ],
                )
                .map_err(storage_error)?;
                let changed = tx
                    .execute(
                        "UPDATE subject_branch_heads SET mode='handoff', record_revision=?3, data=?4, updated_commit_seq=?5
                         WHERE agent_id=?1 AND branch_id=?2 AND record_revision=?6 AND next_step_id=?7",
                        params![
                            fenced.agent_id.to_string(),
                            fenced.branch_id.0.to_string(),
                            fenced.record_revision.0 as i64,
                            serde_json::to_string(&fenced)?,
                            seq.0 as i64,
                            expected_revision.0 as i64,
                            fenced.next_step_id.to_string(),
                        ],
                    )
                    .map_err(storage_error)?;
                if changed != 1 {
                    return Err(ShenkoError::conflict("stale branch head for handoff fence"));
                }
                self.record_subject_commit(&tx, commit_ref, 2)?;
                tx.commit().map_err(storage_error)?;
                Ok(fenced)
            },
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }


    /// Explicitly reconcile a `RetryPending` step blocked on `DispatchLost`
    /// debt by sealing `OperatorReconciled` evidence for the exact same
    /// `active_request_id`. The original attempt row and its `Unknown`
    /// evidence stay immutable; the next loop pass may arm a fresh request id.
    pub fn reconcile_subject_dispatch_debt(
        &self,
        agent_id: EntityId,
        reason: &str,
    ) -> Result<SubjectStep, ShenkoError> {
        let trimmed = reason.trim();
        if trimmed.is_empty() {
            return Err(ShenkoError::conflict(
                "reconciliation reason must not be empty",
            ));
        }
        let (head, step) = self.load_subject(agent_id)?;
        if step.state != SubjectStepState::RetryPending || step.active_attempt_id.is_some() {
            return Err(ShenkoError::conflict(
                "subject step is not blocked on unreconciled dispatch debt",
            ));
        }
        let original_request_id = step.active_request_id.ok_or_else(|| {
            ShenkoError::conflict("subject step holds no original request id to reconcile")
        })?;
        let prev_obj = step.retry_reason_ref.as_ref().ok_or_else(|| {
            ShenkoError::conflict("subject step holds no retry evidence to reconcile")
        })?;
        let prev_bytes = self.cas.read_object(&prev_obj.digest)?;
        let prev_evidence: shenko_types::subject::SubjectRetryEvidence =
            serde_json::from_slice(&prev_bytes)?;
        if prev_bytes.len() as u64 != prev_obj.bytes
            || Digest::blake3(&prev_bytes) != prev_obj.digest
            || prev_evidence.request_id != original_request_id
            || !matches!(
                prev_evidence.fact,
                shenko_types::subject::InferenceRetryFact::DispatchLost { .. }
            )
        {
            return Err(ShenkoError::conflict(
                "subject step retry evidence is not dispatch_lost",
            ));
        }
        let new_evidence = shenko_types::subject::SubjectRetryEvidence {
            request_id: original_request_id,
            fact: shenko_types::subject::InferenceRetryFact::OperatorReconciled {
                reason: trimmed.to_string(),
            },
        };
        let next = self.seal_dispatch_reconciliation(&head, step, new_evidence)?;
        self.journal_runtime_error(
            agent_id,
            crate::RuntimeErrorContext {
                kind: "subject_dispatch_reconciled".into(),
                source_module: module_path!().into(),
                message: format!(
                    "operator reconciled dispatch debt for step {} ({original_request_id}): {trimmed}",
                    next.step_no
                ),
                step_no: Some(next.step_no),
                task_id: None,
                extra: serde_json::json!({
                    "step_id": next.step_id,
                    "original_request_id": original_request_id,
                    "reason": trimmed,
                }),
            },
        );
        Ok(next)
    }

    /// 恢复器在同一 S1 边界核对原 attempt 和外部意图。迟到的确定终局优先采用。
    pub fn reconcile_interrupted_inference(
        &self, head: &SubjectBranchHead, step: &SubjectStep, attempt_id: EntityId,
    ) -> Result<SubjectStep, ShenkoError> {
        let request_id = step.active_request_id.ok_or_else(|| ShenkoError::conflict("missing interrupted request"))?;
        let dispatch_lost_ref = step.retry_reason_ref.clone().ok_or_else(|| ShenkoError::conflict("missing dispatch evidence"))?;
        let evidence = shenko_types::subject::SubjectRetryEvidence { request_id, fact:
            shenko_types::subject::InferenceRetryFact::RuntimeReconciled { attempt_id, dispatch_lost_ref } };
        self.seal_dispatch_reconciliation(head, step.clone(), evidence)
    }

    fn seal_dispatch_reconciliation(
        &self, head: &SubjectBranchHead, step: SubjectStep, new_evidence: shenko_types::subject::SubjectRetryEvidence,
    ) -> Result<SubjectStep, ShenkoError> {
        let bytes = serde_json::to_vec(&new_evidence)?;
        let evidence_ref = self
            .cas
            .seal_object(
                &bytes,
                "application/json",
                "retry_evidence",
                "subject_retry_evidence",
                1,
            )
            .map_err(|error| ShenkoError::storage(error.to_string()))?
            .object;
        let expected_revision = step.record_revision;
        let mut next = step;
        next.retry_reason_ref = Some(evidence_ref);
        next.record_revision = RecordRevision(expected_revision.0 + 1);
        if matches!(new_evidence.fact, shenko_types::subject::InferenceRetryFact::OperatorReconciled { .. }) {
            let authority = self.reserve_operator_reconciliation()?;
            authority.with_mutation(&self.ledger,
                || self.try_upsert_step(&next, head, expected_revision, None, None, &authority),
                |e| matches!(e, ShenkoError::Storage(_)),
            )?;
        } else {
            self.upsert_step(&next, head, expected_revision)?;
        }
        Ok(next)
    }

    /// S0 与结果落账只更新已登记步骤，不允许插入随机新步骤。
    pub fn upsert_step(
        &self,
        step: &SubjectStep,
        expected_head: &SubjectBranchHead,
        expected_revision: RecordRevision,
    ) -> Result<CommitReceipt, ShenkoError> {
        let authority = self.reserve_authority()?;
        authority.with_mutation(&self.ledger,
            || self.try_upsert_step(step, expected_head, expected_revision, None, None, &authority),
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// `upsert_step` for a step entering `AwaitingModel` under quota: the
    /// exact send `claim_send` the admitting gate selected is verified and
    /// claimed inside this same transaction — never re-resolved from a
    /// mutable "latest". With no recorded quota policy the parameter is
    /// ignored entirely.
    pub fn upsert_step_claiming_send(
        &self,
        step: &SubjectStep,
        expected_head: &SubjectBranchHead,
        expected_revision: RecordRevision,
        claim_send: EntityId,
    ) -> Result<CommitReceipt, ShenkoError> {
        let authority = self.reserve_authority()?;
        authority.with_mutation(&self.ledger,
            || {
                self.try_upsert_step(
                    step,
                    expected_head,
                    expected_revision,
                    Some(claim_send),
                    None,
                    &authority,
                )
            },
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// The `AwaitingModel` transition and the armed request identity commit
    /// in ONE transaction (S0). The request can never become
    /// visible without its receipt identity, and the identity can never
    /// become visible without the step that owns it.
    pub fn upsert_step_arming_request(
        &self,
        step: &SubjectStep,
        expected_head: &SubjectBranchHead,
        expected_revision: RecordRevision,
        claim_send: Option<EntityId>,
        attempt: &crate::subject_request::SubjectRequestAttempt,
    ) -> Result<CommitReceipt, ShenkoError> {
        attempt.validate_arm()?;
        if attempt.agent_id != expected_head.agent_id || attempt.send_id != claim_send
            || !crate::subject_request::request_owns_step(attempt, step)
        {
            return Err(ShenkoError::conflict("request attempt does not bind the S0 step and send"));
        }
        // 在排序前排除已知的非法转移。事务在调用授权方前结束，写入时再核对可变事实。
        let previous = {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction().map_err(storage_error)?;
            let (_, previous) = self.validate_step_update(&tx, step, expected_head, expected_revision)?;
            self.subject_request_exists(&tx, attempt)?;
            if crate::quota::quota_gate_open(&tx)? {
                let eligible = match claim_send {
                    Some(send) => crate::quota::quota_send_claimable(&tx, attempt.request_id, send,
                        crate::quota::subject_sealed_output_limit(self, &tx, step)?)?,
                    None => false,
                };
                if !eligible { return Err(ShenkoError::conflict(
                    "recovery_blocked: request has no armed quota reservation; reconcile before dispatch")); }
            }
            previous
        };
        let authority = self.reserve_admission(expected_head, crate::authority::AdmissionPosition {
            key: crate::authority::request_position(&previous), arm_request_id: Some(attempt.request_id),
            aliases: vec![format!("step/{}/revision/{}", step.step_id, previous.record_revision.0)],
            attempt_id: Some(attempt.attempt_id), expected_steps: vec![previous], ..Default::default()
        },
            &serde_json::json!({"kind": "subject.request_arm", "step": step,
                "expected_head": expected_head, "expected_revision": expected_revision,
                "claim_send": claim_send, "attempt": attempt}))?;
        authority.with_mutation(&self.ledger,
            || {
                self.try_upsert_step(
                    step,
                    expected_head,
                    expected_revision,
                    claim_send,
                    Some(attempt),
                    &authority,
                )
            },
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    fn validate_step_update(
        &self, tx: &rusqlite::Transaction<'_>, step: &SubjectStep,
        expected_head: &SubjectBranchHead, expected_revision: RecordRevision,
    ) -> Result<(SubjectBranchHead, SubjectStep), ShenkoError> {
        let head = checked_head(tx, expected_head)?;
        validate_step_binding(&head, step)?;
        let previous = read_step(tx, &head.branch_id, step.step_id)?
            .ok_or_else(|| ShenkoError::not_found("registered subject step"))?;
        validate_step_binding(&head, &previous)?;
        use SubjectStepState::*;
        let legal = matches!(
            (previous.state, step.state),
            (Planned, Preparing)
                | (Preparing, AwaitingModel)
                | (AwaitingModel, ResultRecorded)
                | (AwaitingModel, RetryPending)
                | (RetryPending, RetryPending)
                | (RetryPending, AwaitingModel)
                | (RetryPending, ResultRecorded)
        );
        if !legal
            || previous.record_revision != expected_revision
            || expected_revision.0.checked_add(1) != Some(step.record_revision.0)
            || step.created_by_step_id != previous.created_by_step_id
            || (previous.state != Planned
                && ((step.input_plan_ref != previous.input_plan_ref
                    && !self.retry_may_rebind_input_plan(&previous, step)?)
                    || step.context_revision != previous.context_revision))
            || (previous.active_request_id.is_some()
                && step.active_request_id != previous.active_request_id
                && !self.retry_may_replace_request(&previous, step)?)
            || (previous.active_attempt_id.is_some()
                && step.active_attempt_id != previous.active_attempt_id)
            || step.input_plan_ref.is_none()
            || (step.state == AwaitingModel && step.active_request_id.is_none())
            || (step.state == ResultRecorded
                && (step.model_result_ref.is_none() || step.model_outcome_ref.is_none()))
        {
            return Err(ShenkoError::conflict("stale or invalid subject transition"));
        }
        if previous.state == RetryPending && step.state == RetryPending {
            let original_request_id = previous.active_request_id.ok_or_else(|| {
                ShenkoError::conflict("retry reconciliation requires an original request id")
            })?;
            if step.active_request_id != Some(original_request_id)
                || previous.active_attempt_id.is_some()
                || step.active_attempt_id.is_some()
                || step.model_result_ref.is_some()
                || step.model_outcome_ref.is_some()
                || step.decision_ref.is_some()
                || step.commit_ref.is_some()
            {
                return Err(ShenkoError::conflict(
                    "retry reconciliation must preserve the original request identity and empty outputs",
                ));
            }
            let prev_obj = previous.retry_reason_ref.as_ref().ok_or_else(|| {
                ShenkoError::conflict("retry reconciliation requires prior dispatch_lost evidence")
            })?;
            let prev_bytes = self.cas.read_object(&prev_obj.digest)?;
            let prev_evidence: shenko_types::subject::SubjectRetryEvidence =
                serde_json::from_slice(&prev_bytes)?;
            let prev_is_dispatch_lost = prev_bytes.len() as u64 == prev_obj.bytes
                && shenko_types::object::Digest::blake3(&prev_bytes) == prev_obj.digest
                && prev_evidence.request_id == original_request_id
                && matches!(
                    prev_evidence.fact,
                    shenko_types::subject::InferenceRetryFact::DispatchLost { .. }
                );
            if !prev_is_dispatch_lost {
                return Err(ShenkoError::conflict(
                    "retry_pending self-transition is only legal from dispatch_lost evidence",
                ));
            }
            let next_obj = step.retry_reason_ref.as_ref().ok_or_else(|| {
                ShenkoError::conflict("retry reconciliation requires evidence for the original request")
            })?;
            let next_bytes = self.cas.read_object(&next_obj.digest)?;
            let next_evidence: shenko_types::subject::SubjectRetryEvidence =
                serde_json::from_slice(&next_bytes)?;
            if next_bytes.len() as u64 != next_obj.bytes || Digest::blake3(&next_bytes) != next_obj.digest
                || !next_evidence.reconciled(Some(original_request_id)) {
                return Err(ShenkoError::conflict("reconciliation does not bind the original dispatch"));
            }
            if !matches!(next_evidence.fact, shenko_types::subject::InferenceRetryFact::OperatorReconciled { .. }
                | shenko_types::subject::InferenceRetryFact::RuntimeReconciled { .. }) {
                return Err(ShenkoError::conflict("original dispatch lacks reconciliation evidence"));
            }
            if let shenko_types::subject::InferenceRetryFact::RuntimeReconciled { attempt_id, dispatch_lost_ref } = &next_evidence.fact {
                let attempt = self.read_subject_request_tx(tx, original_request_id)?
                    .ok_or_else(|| ShenkoError::conflict("original request attempt missing"))?;
                let eligible = match (&attempt.state, attempt.latest_terminal()) {
                    // 旧版本队列关闭时也可能记录 DispatchLost。写事务内的 Armed 行仍未跨越派发边界。
                    (crate::subject_request::SubjectRequestState::Armed | crate::subject_request::SubjectRequestState::Dispatched, None) => true,
                    (crate::subject_request::SubjectRequestState::Terminal, Some(terminal)) =>
                        terminal.outcome.pointer("/termination/kind").and_then(|v| v.as_str()) == Some("unknown")
                        || terminal.outcome.pointer("/status/rejected/http_status").and_then(|v| v.as_u64())
                            .and_then(|status| u16::try_from(status).ok())
                            .is_some_and(shenko_types::subject::refusal_is_about_input),
                    _ => false,
                };
                let materialized = crate::subject_request::step_has_effects(tx, step.step_id)?;
                if dispatch_lost_ref != prev_obj || attempt.attempt_id != *attempt_id || attempt.agent_id != head.agent_id
                    || attempt.step_id != step.step_id || Some(&attempt.input_plan_ref) != step.input_plan_ref.as_ref() || !eligible || materialized {
                    return Err(ShenkoError::conflict("original attempt or step effects changed during inference recovery"));
                }
            }
        }
        if previous.state == AwaitingModel && step.state == RetryPending {
            let object = step.retry_reason_ref.as_ref().ok_or_else(|| ShenkoError::conflict("missing retry evidence"))?;
            let fact: shenko_types::subject::SubjectRetryEvidence = serde_json::from_slice(&self.cas.read_object(&object.digest)?)?;
            if fact.reconciled(previous.active_request_id) { return Err(ShenkoError::conflict("reconciliation requires the original dispatch_lost fact")); }
        }
        if previous.state == RetryPending && step.state == AwaitingModel
            && let Some(id) = previous.active_request_id
            && let Some(original) = self.read_subject_request_tx(tx, id)?
            && original.latest_terminal().is_some_and(|t| t.outcome.pointer("/termination/kind").and_then(|v| v.as_str()) == Some("provider_terminal")
                && t.outcome["status"] == "success") {
            return Err(ShenkoError::conflict("original provider terminal arrived before retry admission"));
        }
        if previous.state == RetryPending && step.state == ResultRecorded {
            let request_id = previous.active_request_id.ok_or_else(|| ShenkoError::conflict("late result has no original request"))?;
            let attempt = self.read_subject_request_tx(tx, request_id)?.ok_or_else(|| ShenkoError::conflict("late request missing"))?;
            let terminal = attempt.latest_terminal().filter(|t| t.outcome.pointer("/termination/kind").and_then(|v| v.as_str()) == Some("provider_terminal"))
                .ok_or_else(|| ShenkoError::conflict("late original has no provider terminal"))?;
            let raw = terminal.result_ref.as_ref().ok_or_else(|| ShenkoError::conflict("late original missing sealed response"))?;
            let result: serde_json::Value = serde_json::from_slice(&self.obligation_object_bytes(raw).map_err(|e| ShenkoError::storage(e.to_string()))?)?;
            let outcome = self.recorded_model_outcome(step)?;
            if attempt.step_id != step.step_id || attempt.agent_id != head.agent_id || Some(&attempt.input_plan_ref) != step.input_plan_ref.as_ref()
                || result["request_id"] != serde_json::to_value(request_id)? || result["status"] != "success"
                || result.pointer("/response/raw_response").and_then(|v| v.as_str()) != Some(outcome.raw_response.as_str())
                || result.pointer("/response/content").and_then(|v| v.as_str()).map(|v| Digest::blake3(v.as_bytes())) != Some(outcome.result_ref.digest.clone())
                || result.pointer("/response/stop_reason").and_then(|v| v.as_str()) != Some(outcome.stop_reason.as_str())
                || (outcome.schema_version == 3 && result.pointer("/response/tool_calls").cloned().unwrap_or_else(|| serde_json::json!([])) != serde_json::to_value(&outcome.tool_calls)?) {
                return Err(ShenkoError::conflict("late result differs from original terminal receipt"));
            }
        } else if step.state == RetryPending || previous.state == RetryPending {
            let evidence_ref = if step.state == RetryPending {
                &step.retry_reason_ref
            } else {
                &previous.retry_reason_ref
            };
            let object = evidence_ref.as_ref().ok_or_else(|| {
                ShenkoError::conflict("retry requires positive dispatch evidence")
            })?;
            let bytes = self.cas.read_object(&object.digest)?;
            let evidence: shenko_types::subject::SubjectRetryEvidence =
                serde_json::from_slice(&bytes)?;
            if bytes.len() as u64 != object.bytes
                || shenko_types::object::Digest::blake3(&bytes) != object.digest
                || match step.state {
                    RetryPending => !evidence.valid_for_pending(previous.active_request_id),
                    _ => step.active_request_id == previous.active_request_id || !evidence.permits_retry(previous.active_request_id),
                }
                || previous.active_attempt_id.is_some()
                || step.model_result_ref.is_some()
            {
                return Err(ShenkoError::conflict("request is not proven safe to retry"));
            }
        }
        self.verify_step_objects(step)?;
        Ok((head, previous))
    }

    pub(crate) fn try_upsert_step(
        &self,
        step: &SubjectStep,
        expected_head: &SubjectBranchHead,
        expected_revision: RecordRevision,
        claim_send: Option<EntityId>,
        attempt: Option<&crate::subject_request::SubjectRequestAttempt>,
        authority: &crate::authority::AuthorityReservation,
    ) -> Result<CommitReceipt, ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_error)?;
        authority.check(&tx, self.capabilities.incarnation, Some(expected_head.agent_id))?;
        use SubjectStepState::*;
        let (head, previous) = self.validate_step_update(&tx, step, expected_head, expected_revision)?;
        // Once any quota policy is recorded, dispatch into AwaitingModel is
        // allowed only through the exact send the admitting gate selected:
        // its lineage to this immutable request plus its
        // admitted+armed+unclaimed state are verified and the claim commits
        // in this same transaction, so exactly one step binds each wire
        // send. Recovery or another writer cannot bypass admission and
        // replay an unaccounted call.
        if step.state == AwaitingModel
            && crate::quota::quota_gate_open(&tx)?
        {
            let claimed = match claim_send {
                Some(send_id) => {
                    let output_limit = crate::quota::subject_sealed_output_limit(self, &tx, step)?;
                    let seq = self.ledger.allocate_seq(&tx)?;
                    crate::quota::quota_claim_send(
                        &tx,
                        step.active_request_id.unwrap_or_else(EntityId::nil),
                        send_id,
                        seq,
                        output_limit,
                    )?
                }
                None => false,
            };
            if !claimed {
                return Err(ShenkoError::conflict(
                    "recovery_blocked: request has no armed quota reservation; reconcile before dispatch",
                ));
            }
        }
        if previous.state == Planned {
            self.validate_subject_context(&tx, &head, step)?;
        }
        // A recorded model result is a real fact: its sealed text joins the
        // branch raw history in the SAME transaction, even when the protocol
        // rejects it afterwards.
        if matches!(previous.state, SubjectStepState::AwaitingModel | SubjectStepState::RetryPending)
            && step.state == SubjectStepState::ResultRecorded
        {
            self.append_model_result_fact(&tx, &head, step)?;
        }
        let seq = self.ledger.allocate_seq(&tx)?;
        update_step(&tx, step, expected_revision, seq.0)?;
        let commit_ref = CommitRef::new(self.ledger.ledger_id(), seq);
        if let Some(attempt) = attempt {
            // The armed request identity commits with the very transition
            // that admits it.
            let mut armed = attempt.clone();
            armed.created_commit = commit_ref;
            self.insert_subject_request_tx(&tx, &armed, seq)?;
        }
        authority.record_admission(&tx, commit_ref)?;
        self.record_subject_commit(&tx, commit_ref, 2)?;
        tx.commit().map_err(storage_error)?;
        authority.materialized();
        Ok(self.subject_receipt(
            commit_ref,
            vec![UpdatedEntity {
                entity_id: step.step_id,
                record_revision: step.record_revision,
            }],
        ))
    }

    /// R0 for a conclusive but invalid control result: retain the retired step
    /// and rejection, register a sealed correction or a new Planned input
    /// selection boundary, and CAS only next_step_id.
    /// No S1, disposition, identity change or external intent is admitted here.
    pub fn reject_output_and_replace_step(
        &self,
        retired: &SubjectStep,
        expected_head: &SubjectBranchHead,
        replacement: &SubjectStep,
        page_limit: usize,
    ) -> Result<CommitReceipt, ShenkoError> {
        let authority = self.reserve_authority()?;
        authority.with_mutation(&self.ledger,
            || self.try_reject_output_and_replace_step(retired, expected_head, replacement, page_limit, &authority),
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    fn try_reject_output_and_replace_step(
        &self,
        retired: &SubjectStep,
        expected_head: &SubjectBranchHead,
        replacement: &SubjectStep,
        page_limit: usize,
        authority: &crate::authority::AuthorityReservation,
    ) -> Result<CommitReceipt, ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_error)?;
        authority.check(&tx, self.capabilities.incarnation, Some(expected_head.agent_id))?;
        let mut head = checked_head(&tx, expected_head)?;
        validate_step_binding(&head, retired)?;
        let previous = read_step(&tx, &head.branch_id, retired.step_id)?
            .ok_or_else(|| ShenkoError::not_found("rejected subject step"))?;
        validate_step_binding(&head, &previous)?;
        if previous.state != SubjectStepState::ResultRecorded
            || retired.state != SubjectStepState::Retired
            || retired.record_revision.0 != previous.record_revision.0 + 1
            || retired.active_request_id != previous.active_request_id
            || retired.active_attempt_id != previous.active_attempt_id
            || retired.model_result_ref != previous.model_result_ref
            || retired.model_outcome_ref != previous.model_outcome_ref
            || retired.input_plan_ref != previous.input_plan_ref
            || retired.context_revision != previous.context_revision
            || retired.created_by_step_id != previous.created_by_step_id
            || retired.decision_ref.is_some()
            || retired.commit_ref.is_some()
            || replacement.step_id == retired.step_id
            || replacement.record_revision != RecordRevision(0)
            || replacement.active_request_id.is_some()
            || replacement.active_attempt_id.is_some()
            || replacement.model_result_ref.is_some()
            || replacement.model_outcome_ref.is_some()
            || replacement.decision_ref.is_some()
            || replacement.commit_ref.is_some()
            || replacement.created_by_step_id != previous.created_by_step_id
            || replacement.retry_reason_ref != retired.retry_reason_ref
        {
            return Err(ShenkoError::conflict("invalid rejected-output replacement"));
        }
        self.verify_step_objects(retired)?;
        self.verify_step_objects(replacement)?;
        let reason = retired
            .retry_reason_ref
            .as_ref()
            .ok_or_else(|| ShenkoError::conflict("missing control rejection"))?;
        let rejection: shenko_types::subject::ControlOutputRejection =
            serde_json::from_slice(&self.cas.read_object(&reason.digest)?)?;
        if !matches!(rejection.schema_version, 2 | 3)
            || (rejection.schema_version == 2 && rejection.correction.is_some())
            || (rejection.schema_version == 3 && (rejection.correction.is_none()
                || reason.codec.major != 3 || reason.codec.name != "ControlOutputRejection"
                || reason.store_namespace != "control_rejections"))
            || rejection.supersedes_step_id != previous.step_id
            || rejection.replacement_step_id != replacement.step_id
            || Some(rejection.request_id) != previous.active_request_id
            || Some(&rejection.input_plan_ref) != previous.input_plan_ref.as_ref()
            || Some(&rejection.model_result_ref) != previous.model_result_ref.as_ref()
            || Some(&rejection.model_outcome_ref) != previous.model_outcome_ref.as_ref()
            || !matches!(
                rejection.error.code.as_str(),
                "CONTROL_PROTOCOL_INVALID" | "MODEL_RESULT_INCOMPLETE" | "MODEL_RESULT_EMPTY"
            )
            || rejection.error.scope != shenko_types::error::ErrorScope::Request
            || rejection.error.retry != shenko_types::error::RetryStrategy::NewRevision
        {
            return Err(ShenkoError::conflict(
                "rejection is not bound to recorded result",
            ));
        }
        let reselect = rejection.correction.as_ref().is_some_and(|disposition|
            matches!(disposition.replacement, shenko_types::subject::ControlOutputReplacement::ReselectInput { .. }));
        let valid_shape = if reselect {
            replacement.state == SubjectStepState::Planned
                && replacement.input_plan_ref.is_none() && replacement.context_revision.is_none()
        } else {
            replacement.state == SubjectStepState::Preparing
                && replacement.input_plan_ref.is_some()
                && replacement.input_plan_ref != previous.input_plan_ref
                && replacement.context_revision.is_some()
                && replacement.context_revision == previous.context_revision.and_then(|revision| revision.checked_add(1))
        };
        if !valid_shape { return Err(ShenkoError::conflict("rejection replacement mode differs from step shape")); }
        self.validate_correction_projection(&tx, &head, &previous, replacement, &rejection, page_limit)?;
        if reselect { self.requeue_rejected_inputs(&tx, &head, &previous)?; }
        // The canonical runtime feedback joins the branch raw history in the
        // SAME transaction as the retirement and the correction step, so
        // rejected or incomplete output is never read as accepted work.
        self.append_rejection_fact(&tx, &head, retired, &rejection)?;
        self.recorded_model_outcome(&previous)?;
        let receipt = self.replace_subject_step(&tx, &mut head, &previous, retired, replacement)?;
        tx.commit().map_err(storage_error)?;
        Ok(receipt)
    }

    pub(crate) fn replace_subject_step(
        &self, tx: &rusqlite::Transaction<'_>, head: &mut SubjectBranchHead,
        previous: &SubjectStep, retired: &SubjectStep, replacement: &SubjectStep,
    ) -> Result<CommitReceipt, ShenkoError> {
        let expected_revision = head.record_revision;
        head.next_step_id = replacement.step_id;
        head.record_revision = RecordRevision(head.record_revision.0 + 1);
        validate_step_binding(head, replacement)?;
        let seq = self.ledger.allocate_seq(tx)?;
        let commit_ref = CommitRef::new(self.ledger.ledger_id(), seq);
        update_step(tx, retired, previous.record_revision, seq.0)?;
        // A duplicate replacement ID fails the entire transaction, including
        // retirement, so the head can never point at a missing/retired step.
        insert_step(tx, replacement, seq.0)?;
        let changed = tx.execute(
            "UPDATE subject_branch_heads SET next_step_id=?1, record_revision=?2, data=?3, updated_commit_seq=?4
             WHERE agent_id=?5 AND branch_id=?6 AND record_revision=?7 AND next_step_id=?8",
            params![replacement.step_id.to_string(), head.record_revision.0 as i64,
                serde_json::to_string(head)?, seq.0 as i64, head.agent_id.to_string(),
                head.branch_id.0.to_string(), expected_revision.0 as i64,
                previous.step_id.to_string()],
        ).map_err(storage_error)?;
        if changed != 1 {
            return Err(ShenkoError::conflict("stale branch head"));
        }
        self.record_subject_commit(tx, commit_ref, 3)?;
        Ok(self.subject_receipt(
            commit_ref,
            vec![
                UpdatedEntity {
                    entity_id: retired.step_id,
                    record_revision: retired.record_revision,
                },
                UpdatedEntity {
                    entity_id: head.agent_id,
                    record_revision: head.record_revision,
                },
                UpdatedEntity {
                    entity_id: replacement.step_id,
                    record_revision: replacement.record_revision,
                },
            ],
        ))
    }

    /// S1：条件更新 step/head，并原子插入真实 planned 后继。
    pub fn commit_step_and_advance_head(
        &self,
        step: &SubjectStep,
        expected_head: &SubjectBranchHead,
        next_step_id: EntityId,
    ) -> Result<CommitReceipt, ShenkoError> {
        let (previous, expected_tasks) = {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction().map_err(storage_error)?;
            let (head, previous, decision) = self.validate_step_commit(&tx, step, expected_head, next_step_id)?;
            let mut tasks = std::collections::BTreeMap::new();
            for intent in &decision.child_dialogue_intents {
                if intent.direction != shenko_types::subject::DialogueDirection::ToChild { continue; }
                if let Some(task) = crate::child::read_task(&tx, intent.target_task_id).map_err(storage_error)?
                    && task.agent_id == head.agent_id && !task.is_terminal() && task.abort_request.is_none()
                    && crate::child::task_in_current_branch(&tx, &task, &head).map_err(storage_error)?
                {
                    tasks.insert(task.task_id, task);
                }
            }
            for control in &decision.output.controls {
                if let shenko_types::output::OutputAction::DelegateModel { spec } = &control.action
                    && let Some(continued) = spec.continue_task_id
                    && let Some(task) = crate::child::read_task(&tx, continued).map_err(storage_error)?
                {
                    // Continuation allocation consumes the finished source's
                    // record revision, independently of the main S1 head.
                    tasks.insert(task.task_id, task);
                }
            }
            (previous, tasks.into_values().collect::<Vec<_>>())
        };
        let mut aliases = vec![format!("step/{}/revision/{}", step.step_id, previous.record_revision.0)];
        aliases.extend(expected_tasks.iter().map(crate::authority::task_revision_position));
        let position = crate::authority::AdmissionPosition {
            key: step_successor_position_key(expected_head),
            aliases, expected_tasks, expected_steps: vec![previous],
            bind_parent: true, ..Default::default()
        };
        if self.has_commit_authority() {
            let tasks = position.expected_tasks.clone();
            let steps = position.expected_steps.clone();
            match self.prepare_step_transition(step, expected_head, next_step_id, position.clone()) {
                Ok((prepared, fresh)) => {
                    if !fresh { self.mark_step_reorder(&prepared.admission)?; }
                    let authority = self.reserve_sealed_admission(prepared.admission.clone(), tasks, steps)?;
                    let applied = self.apply_step_transition(&prepared.transition_ref,
                        step, expected_head, next_step_id, &authority, false);
                    if matches!(&applied, Err(ShenkoError::Conflict(_)))
                        && authority.grant().is_none()
                        && let Err(cleanup_err) = self.discard_ungranted_prepared_step_transition(
                            &prepared.admission,
                            step,
                            expected_head,
                            next_step_id,
                            &authority,
                        )
                    {
                        tracing::warn!(
                            action_id = %prepared.admission.action_id,
                            err = %cleanup_err,
                            "failed to discard ungranted prepared step transition after conflict"
                        );
                    }
                    return applied;
                }
                Err(error) if crate::control_transition::capture_budget_refusal(&error) => {
                    // Only exact capacity refusal before durable preparation
                    // may use the original plan's ordinary ordered admission.
                    // Prepared/chosen application errors returned above never
                    // enter this path. The ordinary transaction still checks
                    // the original head, step and live authority reservation.
                    self.journal_capture_budget_refusal(expected_head, step, &error);
                    // 容量不足可能发生在捕获回调之前。回滚试写完整 S1，避免已知的
                    // 意图绑定、处置或后继冲突在普通路径排序后才暴露。
                    let authority = self.reserve_authority()?;
                    authority.with_mutation(&self.ledger, || {
                        let mut conn = self.ledger.conn.lock();
                        let tx = crate::timing::immediate(&mut conn).map_err(storage_error)?;
                        authority.check(&tx, self.capabilities.incarnation, Some(expected_head.agent_id))?;
                        let commit = CommitRef::new(self.ledger.ledger_id(), self.ledger.allocate_seq(&tx)?);
                        self.apply_step_commit_tx(&tx, step, expected_head, next_step_id, commit)?;
                        tx.rollback().map_err(storage_error)
                    }, |error| matches!(error, ShenkoError::Storage(_)))?;
                }
                Err(error) => return Err(error),
            }
        }
        let authority = self.reserve_admission(expected_head, position,
            &serde_json::json!({"kind": "subject.step_commit", "step": step,
                "expected_head": expected_head, "next_step_id": next_step_id}))?;
        authority.with_mutation(&self.ledger,
            || self.try_commit_step_and_advance_head(step, expected_head, next_step_id, &authority),
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// Whether an unmaterialized prepared step transition currently reserves
    /// the successor action position for `expected_head`.
    pub fn has_prepared_step_transition(
        &self,
        expected_head: &SubjectBranchHead,
    ) -> Result<bool, ShenkoError> {
        let action_id = step_commit_action(expected_head);
        let conn = self.ledger.conn.lock();
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM control_prepared_transitions WHERE action_id=?1)",
                [action_id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        Ok(exists)
    }

    /// Record that the canonical S1 path could not freeze this transition.
    ///
    /// The separate fail-soft journal reports only the observed capacity
    /// refusal, before attempting the original plan's ordinary admission.
    /// It makes no claim that admission or COMMIT succeeded. A journal failure
    /// retains the normal dropped count.
    fn journal_capture_budget_refusal(
        &self,
        head: &SubjectBranchHead,
        step: &SubjectStep,
        error: &ShenkoError,
    ) {
        self.journal_runtime_error(head.agent_id, crate::raw_session::RuntimeErrorContext {
            kind: "store_capture_budget".into(),
            source_module: module_path!().into(),
            message: format!(
                "canonical S1 capture refused before durable preparation; attempting ordinary admission of the original decision; admission and COMMIT are not yet confirmed: {error}"
            ),
            step_no: Some(step.step_no),
            task_id: None,
            extra: serde_json::json!({
                "branch_id": head.branch_id.clone(),
                "capture_budget_bytes": crate::control_transition::MAX_CAPTURE_BYTES,
                "image_budget_bytes": crate::control_transition::MAX_IMAGE_BYTES,
            }),
        });
    }

    fn validate_step_commit(
        &self, tx: &rusqlite::Transaction<'_>, step: &SubjectStep,
        expected_head: &SubjectBranchHead, next_step_id: EntityId,
    ) -> Result<(SubjectBranchHead, SubjectStep, shenko_types::subject::StepDecision), ShenkoError> {
        let head = checked_head(tx, expected_head)?;
        validate_step_binding(&head, step)?;
        let previous = read_step(tx, &head.branch_id, step.step_id)?
            .ok_or_else(|| ShenkoError::not_found("registered subject step"))?;
        validate_step_binding(&head, &previous)?;
        if previous.state != SubjectStepState::ResultRecorded
            || step.state != SubjectStepState::Committed
            || previous.record_revision.0.checked_add(1) != Some(step.record_revision.0)
            || next_step_id == EntityId::nil() || next_step_id == step.step_id
            || step.step_no == u64::MAX || head.record_revision.0 == u64::MAX
            || step.active_request_id != previous.active_request_id
            || step.active_attempt_id != previous.active_attempt_id
            || step.model_result_ref != previous.model_result_ref
            || step.model_outcome_ref != previous.model_outcome_ref
            || step.input_plan_ref != previous.input_plan_ref
            || step.context_revision != previous.context_revision
            || step.created_by_step_id != previous.created_by_step_id
        {
            return Err(ShenkoError::conflict("S1 requires current recorded result"));
        }
        self.verify_step_objects(step)?;
        let outcome = self.recorded_model_outcome(step)?;
        if !outcome.is_complete() {
            return Err(ShenkoError::conflict("S1 requires a complete model result"));
        }
        let decision_ref = step
            .decision_ref
            .as_ref()
            .ok_or_else(|| ShenkoError::conflict("S1 missing decision"))?;
        let decision: shenko_types::subject::StepDecision =
            serde_json::from_slice(&self.cas.read_object(&decision_ref.digest)?)?;
        if !crate::channel::ADMITTED_DECISION_SCHEMA_VERSIONS.contains(&decision.schema_version)
            || decision.output.schema_version != crate::channel::output_schema_for(&decision.input_plan_ref)
            || decision.output.step_id != step.step_id
            || Some(&decision.output.raw_ref) != step.model_result_ref.as_ref()
            || decision.step_id != step.step_id
            || decision.successor_step_id != next_step_id
            || Some(&decision.input_plan_ref) != step.input_plan_ref.as_ref()
            || decision.model_result_ref != step.model_result_ref
        {
            return Err(ShenkoError::conflict("decision/step/successor mismatch"));
        }
        if decision.output.schema_version == 6 {
            self.validate_native_controls(tx, &decision, &outcome)?;
        }
        self.validate_decision_controls(tx, &head, step, &decision)?;
        Ok((head, previous, decision))
    }

    pub(crate) fn try_commit_step_and_advance_head(
        &self,
        step: &SubjectStep,
        expected_head: &SubjectBranchHead,
        next_step_id: EntityId,
        authority: &crate::authority::AuthorityReservation,
    ) -> Result<CommitReceipt, ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(storage_error)?;
        authority.check(&tx, self.capabilities.incarnation, Some(expected_head.agent_id))?;
        let commit_ref = CommitRef::new(self.ledger.ledger_id(), self.ledger.allocate_seq(&tx)?);
        let receipt = self.apply_step_commit_tx(&tx, step, expected_head, next_step_id, commit_ref)?;
        authority.record_admission(&tx, commit_ref)?;
        self.record_subject_commit(&tx, commit_ref, 4)?;
        tx.commit().map_err(storage_error)?;
        authority.materialized();
        Ok(receipt)
    }

    /// The ordinary S1 transaction body. Canonical admission evaluates it once
    /// in a rollback savepoint and seals its exact result before consensus.
    /// Applying a learned result never calls this body again.
    pub(crate) fn apply_step_commit_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,
        step: &SubjectStep,
        expected_head: &SubjectBranchHead,
        next_step_id: EntityId,
        commit_ref: CommitRef,
    ) -> Result<CommitReceipt, ShenkoError> {
        let (mut head, previous, decision) = self.validate_step_commit(tx, step, expected_head, next_step_id)?;
        let seq = commit_ref.seq;
        // Identity is settled under the SAME IMMEDIATE transaction as S1. The
        // intent carries the S0 revision; never rebase model edits onto latest.
        use shenko_types::identity::{IdentityOutcome, IdentityReceipt, IdentitySource};
        let current_identity = crate::identity::read_latest(tx, head.agent_id)?;
        let actual_revision = current_identity.as_ref().map(|p| p.revision);
        let outcome = if let Some(intent) = &decision.identity_intent {
            let frozen: serde_json::Value =
                serde_json::from_slice(&self.cas.read_object(&decision.input_plan_ref.digest)?)?;
            if frozen
                .get("identity_provider_revision")
                .and_then(|v| v.as_str())
                != Some(intent.provider_revision.as_str())
                || !crate::store::admitted_input_plan_schema(
                    frozen.get("schema_version").and_then(|v| v.as_u64()),
                )
                || frozen
                    .pointer("/identity/revision")
                    .and_then(|v| v.as_u64())
                    != Some(intent.expected_revision)
                || intent.proposed.agent_id != head.agent_id
                || intent.proposed.revision != intent.expected_revision + 1
                || intent.proposed.source
                    != (IdentitySource::Subject {
                        step_id: step.step_id,
                        step_no: step.step_no,
                    })
            {
                return Err(ShenkoError::conflict(
                    "identity intent is not bound to its S0 snapshot/source",
                ));
            }
            if actual_revision != Some(intent.expected_revision) {
                IdentityOutcome::Conflict {
                    expected_revision: intent.expected_revision,
                    actual_revision,
                }
            } else {
                crate::identity::insert(tx, &intent.proposed)?;
                IdentityOutcome::Applied {
                    expected_revision: intent.expected_revision,
                    revision: intent.proposed.revision,
                }
            }
        } else {
            IdentityOutcome::Unchanged {
                revision: actual_revision,
            }
        };
        let identity_receipt = IdentityReceipt {
            step_id: step.step_id,
            intent_id: decision.identity_intent.as_ref().map(|i| i.intent_id),
            outcome,
            committed_at: commit_ref,
        };
        tx.execute(
            "INSERT INTO subject_identity_receipts (step_id,data,commit_seq) VALUES (?1,?2,?3)",
            params![
                step.step_id.to_string(),
                serde_json::to_string(&identity_receipt)?,
                seq.0 as i64
            ],
        )
        .map_err(storage_error)?;
        // The semantic wait is settled in the SAME transaction as the decision,
        // the dispositions, the head and the successor. The current wait is
        // read inside this transaction, and a stale or late change is settled
        // as a typed receipt instead of failing the whole S1.
        let wait_receipt = self.apply_semantic_wait(
            tx,
            &head,
            step,
            &decision,
            commit_ref,
            seq.0,
        )?;
        let obligation_receipts = self.apply_obligation_changes(tx, &head, step, &decision, commit_ref)?;
        let mut step = step.clone();
        step.commit_ref = Some(commit_ref);
        let successor = SubjectStep {
            step_id: next_step_id,
            branch_id: head.branch_id.clone(),
            step_no: step.step_no + 1,
            expected_parent_commit: commit_ref,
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
            created_by_step_id: Some(step.step_id),
        };
        update_step(tx, &step, previous.record_revision, seq.0)?;
        // 与 S1 同事务保存处置索引；I 只据此确认，不把送入内存 channel 当消费。
        // deferred 可由后续步继续处理，已接受的处置不能产生第二份决定/外部意图。
        // The full EventDisposition JSON is stored, so a later committed step
        // can re-dispose a deferred event with its richer reason/priority and
        // readers can audit the authored control. The deferred-only upgrade
        // accepts both legacy bare-enum rows and the new object rows.
        for disposition in &decision.event_dispositions {
            let ancestor_terminal: bool = tx.query_row(
                "WITH RECURSIVE lineage(branch_id, depth) AS (
                     SELECT ?1, 0
                     UNION ALL
                     SELECT f.parent_branch_id, l.depth + 1
                     FROM subject_branch_forks f
                     JOIN lineage l ON f.branch_id = l.branch_id
                     WHERE l.depth < (SELECT COUNT(*) FROM subject_branch_forks)
                 )
                 SELECT EXISTS(
                     SELECT 1 FROM subject_event_dispositions d
                     JOIN lineage l ON l.branch_id = d.branch_id
                     WHERE l.depth > 0 AND d.event_id = ?2
                       AND d.disposition != '\"deferred\"'
                       AND COALESCE(json_extract(d.disposition,'$.disposition'),'') != 'deferred'
                 )",
                params![head.branch_id.0.to_string(), disposition.event_id.to_string()],
                |row| row.get(0),
            ).map_err(storage_error)?;
            if ancestor_terminal {
                return Err(ShenkoError::conflict(
                    "event already disposed by a committed step",
                ));
            }
            let stored = serde_json::to_string(&disposition)?;
            let changed = tx.execute(
                "INSERT INTO subject_event_dispositions (branch_id,event_id,step_id,disposition,commit_seq)
                 VALUES (?1,?2,?3,?4,?5)
                 ON CONFLICT(branch_id,event_id) DO UPDATE SET
                     step_id=excluded.step_id, disposition=excluded.disposition, commit_seq=excluded.commit_seq
                 WHERE subject_event_dispositions.disposition='\"deferred\"'
                    OR json_extract(subject_event_dispositions.disposition,'$.disposition')='deferred'",
                params![head.branch_id.0.to_string(), disposition.event_id.to_string(),
                    step.step_id.to_string(), stored, seq.0 as i64],
            ).map_err(storage_error)?;
            if changed != 1 {
                return Err(ShenkoError::conflict(
                    "event already disposed by a committed step",
                ));
            }
        }
        self.settle_child_subject_dialogue(
            tx, &head, &step, &decision.event_dispositions, seq.0,
        )?;
        self.enqueue_subject_intents(tx, &head, &step, &decision, commit_ref, false)?;
        // The model result is a whole unit of the durable stream journal,
        // bound to its request/attempt identity and committed with the step:
        // a reconnecting UI or recovering consumer reads it back instead of
        // trusting a callback that died with the process.
        if let Some(model_result_ref) = &step.model_result_ref {
            let raw = self.cas.read_object(&model_result_ref.digest)?;
            let data = String::from_utf8(raw).unwrap_or_else(|_| {
                serde_json::to_string(model_result_ref).unwrap_or_else(|_| "{}".into())
            });
            self.journal_step_model_result(
                tx,
                head.agent_id,
                &head.branch_id.0.to_string(),
                step.step_no as i64,
                &serde_json::json!({
                    "request_id": step.active_request_id,
                    "attempt_id": step.active_attempt_id,
                    "step_id": step.step_id,
                    "result_ref": model_result_ref,
                })
                .to_string(),
                &data,
                seq,
            )?;
        }
        // The handled wait policy intent carries the exact receipt of this
        // step. It is settled, never left ready and never left blocked.
        self.settle_semantic_wait_intent(tx, &wait_receipt, seq.0)?;
        self.settle_obligation_intents(tx, &obligation_receipts, seq.0)?;
        self.append_committed_intent_facts(tx, &head, &step, &decision)?;
        // INSERT 的全局 step_id 主键使后继身份冲突导致整笔回滚。
        insert_step(tx, &successor, seq.0)?;
        head.committed_step_no = step.step_no;
        head.committed_step_id = Some(step.step_id);
        head.committed_at = commit_ref;
        head.next_step_id = next_step_id;
        head.record_revision = RecordRevision(head.record_revision.0 + 1);
        let changed = tx.execute(
            "UPDATE subject_branch_heads SET committed_step_no=?1, committed_step_id=?2, next_step_id=?3, record_revision=?4, data=?5, updated_commit_seq=?6
             WHERE agent_id=?7 AND branch_id=?8 AND record_revision=?9 AND next_step_id=?10",
            params![head.committed_step_no as i64, step.step_id.to_string(), next_step_id.to_string(), head.record_revision.0 as i64,
                serde_json::to_string(&head)?, seq.0 as i64, head.agent_id.to_string(), head.branch_id.0.to_string(),
                expected_head.record_revision.0 as i64, expected_head.next_step_id.to_string()],
        ).map_err(storage_error)?;
        if changed != 1 {
            return Err(ShenkoError::conflict("stale branch head"));
        }
        Ok(self.subject_receipt(
            commit_ref,
            vec![
                UpdatedEntity {
                    entity_id: step.step_id,
                    record_revision: step.record_revision,
                },
                UpdatedEntity {
                    entity_id: head.agent_id,
                    record_revision: head.record_revision,
                },
                UpdatedEntity {
                    entity_id: successor.step_id,
                    record_revision: successor.record_revision,
                },
            ],
        ))
    }

    /// Whether this transition may replace the request identity with a new
    /// attempt. Only a `RetryPending` step whose sealed retry evidence binds
    /// to the PREVIOUS request may do that: the previous attempt's outcome
    /// permits another send. An unresolved dispatch keeps its original identity.
    fn retry_may_replace_request(
        &self,
        previous: &SubjectStep,
        step: &SubjectStep,
    ) -> Result<bool, ShenkoError> {
        if previous.state != SubjectStepState::RetryPending
            || step.state != SubjectStepState::AwaitingModel
            || step.active_request_id.is_none() || step.active_request_id == previous.active_request_id
        {
            return Ok(false);
        }
        let Some(object) = previous.retry_reason_ref.as_ref() else {
            return Ok(false);
        };
        let bytes = self.cas.read_object(&object.digest)?;
        if bytes.len() as u64 != object.bytes || Digest::blake3(&bytes) != object.digest {
            return Err(ShenkoError::ObjectClosureIncomplete { missing_count: 1 });
        }
        let evidence: shenko_types::subject::SubjectRetryEvidence =
            serde_json::from_slice(&bytes)?;
        Ok(evidence.permits_retry(previous.active_request_id))
    }

    /// Re-binding a sealed S0 `input_plan_ref` across a retry is strictly limited
    /// to `(RetryPending, AwaitingModel)` when `previous.retry_reason_ref` is
    /// verified `OperatorReconciled` evidence matching `previous.active_request_id`.
    /// Historical `subject_request_attempts` rows and their old CAS plans stay
    /// immutable, and `context_revision` remains strictly unchanged.
    fn retry_may_rebind_input_plan(
        &self,
        previous: &SubjectStep,
        step: &SubjectStep,
    ) -> Result<bool, ShenkoError> {
        if previous.state != SubjectStepState::RetryPending
            || step.state != SubjectStepState::AwaitingModel
        {
            return Ok(false);
        }
        let Some(original_request_id) = previous.active_request_id else {
            return Ok(false);
        };
        let Some(object) = previous.retry_reason_ref.as_ref() else {
            return Ok(false);
        };
        let bytes = self.cas.read_object(&object.digest)?;
        if bytes.len() as u64 != object.bytes || Digest::blake3(&bytes) != object.digest {
            return Err(ShenkoError::ObjectClosureIncomplete { missing_count: 1 });
        }
        let evidence: shenko_types::subject::SubjectRetryEvidence =
            serde_json::from_slice(&bytes)?;
        Ok(evidence.reconciled(Some(original_request_id)))
    }

    /// Validate the authored S1 controls before the decision is durable:
    /// dispositions never require an authored reason (a neutral default is
    /// written for non-acknowledged blanks), attention switches are
    /// bounded, and every applied steering record binds to a real admitted
    /// steer submission whose event was actually selected into this step's
    /// sealed S0.
    fn validate_decision_controls(
        &self,
        tx: &rusqlite::Connection,
        head: &SubjectBranchHead,
        step: &SubjectStep,
        decision: &shenko_types::subject::StepDecision,
    ) -> Result<(), ShenkoError> {
        use shenko_types::subject::{
            AppliedSteeringRecord, AttentionPhase, AttentionState,
        };
        if let Some(policy) = &decision.attention_policy {
            if policy.reason.trim().is_empty() {
                return Err(ShenkoError::conflict("attention decision requires a reason"));
            }
            let phase = policy.effective_phase();
            if matches!(phase, AttentionPhase::Proposed | AttentionPhase::Active)
                && (policy.sources.is_empty() || policy.review_after.is_none())
            {
                return Err(ShenkoError::conflict(
                    "proposed or active attention requires sources and a review time",
                ));
            }
            if (matches!(phase, AttentionPhase::Proposed | AttentionPhase::Active)
                && policy.state != AttentionState::Off)
                || (matches!(phase, AttentionPhase::Ending | AttentionPhase::Off)
                    && policy.state != AttentionState::Active)
            {
                return Err(ShenkoError::conflict("attention phase contradicts the effective state"));
            }
            if policy.tasks.iter().any(|task| *task == EntityId::nil()) {
                return Err(ShenkoError::conflict("attention task scope contains a nil task id"));
            }
            if let Some(rule) = &policy.penetration
                && rule.sources.is_empty() && rule.tasks.is_empty()
            {
                return Err(ShenkoError::conflict("attention penetration rule must name a source or task"));
            }
        }
        // 只承认封存的本轮输入和当时该分支可见的历史原件。
        if decision
            .pending_obligations
            .iter()
            .any(|obligation| obligation.origin_event_id.is_some())
        {
            // The selected set must come from the authenticated sealed object:
            // a pathname swapped under the referenced digest would otherwise
            // decide membership for a promise the subject never authorized.
            let frozen: serde_json::Value = serde_json::from_slice(
                &self
                    .obligation_object_bytes(&decision.input_plan_ref)
                    .map_err(|error| ShenkoError::storage(error.to_string()))?,
            )?;
            let source = frozen.pointer("/context/source")
                .map(|value| serde_json::from_value::<crate::raw_session::SubjectContextRef>(value.clone()))
                .transpose()?;
            for origin in decision.pending_obligations.iter().filter_map(|o| o.origin_event_id) {
                if frozen["events"].as_array().is_some_and(|events|
                    events.iter().any(|event| event["event_id"] == origin.to_string())) {
                    continue;
                }
                if let Some(source) = &source
                    && source.scope_id == EntityId(head.branch_id.0)
                    && Self::obligation_origin_in_history_on(tx, source, origin)? {
                    continue;
                }
                return Err(ShenkoError::conflict("obligation origin is outside the sealed branch history"));
            }
        }
        // An acknowledgement of an unknown external effect names a case that
        // was actually carried into this step's S0 (X11), and its
        // reason pointers must be evidence that case already carries. The
        // subject may not accept an uncertainty it was never shown, and may
        // not cite a receipt it was not given.
        if !decision.unknown_acknowledgements.is_empty() {
            if decision.schema_version < crate::channel::RECONCILIATION_DECISION_SCHEMA_VERSION {
                return Err(ShenkoError::conflict(
                    "an older decision schema cannot carry reconciliation acknowledgements",
                ));
            }
            let frozen: serde_json::Value = serde_json::from_slice(
                &self.cas.read_object(&decision.input_plan_ref.digest)?,
            )?;
            let docket: Vec<String> = frozen
                .get("reconciliation_docket")
                .and_then(|value| value.as_array())
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|entry| {
                            entry
                                .pointer("/case/case_id")
                                .and_then(|value| value.as_str())
                                .map(str::to_owned)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut seen = std::collections::HashSet::new();
            for acknowledgement in &decision.unknown_acknowledgements {
                if acknowledgement.acknowledgement_id == EntityId::nil() {
                    return Err(ShenkoError::conflict(
                        "reconciliation acknowledgement without an identity",
                    ));
                }
                if acknowledgement.remaining_impact.trim().is_empty() {
                    return Err(ShenkoError::conflict(
                        "reconciliation acknowledgement requires the remaining impact",
                    ));
                }
                if acknowledgement.remaining_impact.len() > 64 * 1024 {
                    return Err(ShenkoError::conflict(
                        "reconciliation acknowledgement remaining impact is too large",
                    ));
                }
                if !seen.insert(acknowledgement.case_id) {
                    return Err(ShenkoError::conflict(
                        "duplicate reconciliation acknowledgement for one case",
                    ));
                }
                if !docket
                    .iter()
                    .any(|case_id| case_id == &acknowledgement.case_id.to_string())
                {
                    return Err(ShenkoError::conflict(
                        "acknowledgement names a case that was not carried into this step",
                    ));
                }
                let (owner, state, data): (Option<String>, String, String) = tx
                    .query_row(
                        "SELECT agent_id,state,data FROM reconciliation_cases WHERE case_id=?1",
                        params![acknowledgement.case_id.to_string()],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()
                    .map_err(storage_error)?
                    .ok_or_else(|| {
                        ShenkoError::conflict("reconciliation case not found")
                    })?;
                let expected_owner = head.agent_id.to_string();
                if owner.as_deref() != Some(expected_owner.as_str()) {
                    return Err(ShenkoError::conflict(
                        "reconciliation case belongs to another subject",
                    ));
                }
                if !matches!(state.as_str(), "open" | "working" | "waiting") {
                    return Err(ShenkoError::conflict(
                        "reconciliation case is already decided",
                    ));
                }
                if acknowledgement.reason_refs.is_empty() {
                    return Err(ShenkoError::conflict(
                        "acknowledgement requires the evidence its reading rests on",
                    ));
                }
                let case: shenko_types::evidence::ReconciliationCase =
                    serde_json::from_slice(data.as_bytes())?;
                for reason in &acknowledgement.reason_refs {
                    if !case.evidence_refs.contains(reason) {
                        return Err(ShenkoError::conflict(
                            "acknowledgement cites evidence this case does not carry",
                        ));
                    }
                }
            }
        }
        if !decision.applied_steering_refs.is_empty() {
            let frozen: serde_json::Value = serde_json::from_slice(
                &self
                    .cas
                    .read_object(&decision.input_plan_ref.digest)?,
            )?;
            let selected_events: Vec<serde_json::Value> = frozen
                .get("events")
                .and_then(|value| value.as_array())
                .cloned()
                .unwrap_or_default();
            for steer_ref in &decision.applied_steering_refs {
                let record: AppliedSteeringRecord =
                    serde_json::from_slice(&self.cas.read_object(&steer_ref.digest)?)?;
                if record.schema_version != 1
                    || record.decided_at_step_id != step.step_id
                {
                    return Err(ShenkoError::conflict("stale applied steering record"));
                }
                let event = selected_events
                    .iter()
                    .find(|event| {
                        event
                            .get("event_id")
                            .and_then(|value| value.as_str())
                            .map(str::to_owned)
                            == Some(record.steer_event_id.to_string())
                    })
                    .ok_or_else(|| {
                        ShenkoError::conflict(
                            "steering is not bound to a selected input event",
                        )
                    })?;
                let payload = event
                    .get("payload")
                    .ok_or_else(|| ShenkoError::conflict("steering event has no payload"))?;
                let submission_id = payload
                    .get("submission_id")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| {
                        ShenkoError::conflict(
                            "steering event is not a web steer submission",
                        )
                    })?;
                if submission_id != record.steer_submission_id {
                    return Err(ShenkoError::conflict(
                        "steering record does not match its admitted submission",
                    ));
                }
                let mode = payload
                    .get("mode")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default();
                if mode != record.mode {
                    return Err(ShenkoError::conflict(
                        "steering record mode does not match the sealed event payload",
                    ));
                }
                let admitted: Option<String> = tx
                    .query_row(
                        "SELECT submission_id FROM web_input_submissions
                         WHERE agent_id=?1 AND submission_id=?2",
                        params![head.agent_id.to_string(), submission_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(storage_error)?;
                if admitted.is_none() {
                    return Err(ShenkoError::conflict(
                        "steering submission was not admitted for this agent",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Read terminal evidence bound to this exact result/request, independently
    /// of whether it is complete enough to admit actions.
    pub fn recorded_model_outcome(
        &self,
        step: &SubjectStep,
    ) -> Result<shenko_types::subject::SubjectModelOutcome, ShenkoError> {
        let object = step.model_outcome_ref.as_ref().ok_or_else(|| {
            ShenkoError::conflict("missing model terminal evidence; migrate/reconcile explicitly")
        })?;
        let bytes = self.cas.read_object(&object.digest)?;
        if object.locator.is_empty()
            || bytes.len() as u64 != object.bytes
            || shenko_types::object::Digest::blake3(&bytes) != object.digest
        {
            return Err(ShenkoError::ObjectClosureIncomplete { missing_count: 1 });
        }
        let outcome: shenko_types::subject::SubjectModelOutcome = serde_json::from_slice(&bytes)?;
        // The plan-codec equivalence only has something to compare against
        // while the plan seal exists. Object GC retires input plans outside
        // the recovery window and `read_step` then hides the (possibly
        // reclaimed) reference, so a historical reader sees
        // `input_plan_ref: None` on an otherwise exactly bound step: the
        // sealed outcome stays self-describing and its request/result
        // bindings below still carry the identity.
        let plan_is_native = step.input_plan_ref.as_ref().is_some_and(|plan| {
            plan.codec.name == "subject_step_input" && plan.codec.major >= 17
        });
        if !matches!(outcome.schema_version, 2 | 3)
            || (step.input_plan_ref.is_some()
                && (outcome.schema_version == 3) != plan_is_native)
            || (outcome.schema_version == 2 && !outcome.tool_calls.is_empty())
            || Some(outcome.request_id) != step.active_request_id
            || Some(&outcome.result_ref) != step.model_result_ref.as_ref()
        {
            return Err(ShenkoError::conflict(
                "model terminal evidence/result mismatch",
            ));
        }
        Ok(outcome)
    }

    fn verify_step_objects(&self, step: &SubjectStep) -> Result<(), ShenkoError> {
        for object in [
            &step.input_plan_ref,
            &step.model_result_ref,
            &step.model_outcome_ref,
            &step.decision_ref,
            &step.retry_reason_ref,
        ]
        .into_iter()
        .flatten()
        {
            if object.locator.is_empty() { return Err(ShenkoError::ObjectClosureIncomplete { missing_count: 1 }); }
            self.cas.verify_object(object)?;
        }
        Ok(())
    }

    pub(crate) fn record_subject_commit(
        &self,
        tx: &rusqlite::Transaction<'_>,
        commit: CommitRef,
        count: i64,
    ) -> Result<(), ShenkoError> {
        tx.execute("INSERT INTO commit_log (ledger_id, seq, incarnation, entity_count) VALUES (?1,?2,?3,?4)",
            params![commit.ledger_id.to_string(), commit.seq.0 as i64, self.capabilities.incarnation.to_string(), count])
            .map_err(storage_error)?;
        Ok(())
    }

    pub(crate) fn subject_receipt(&self, commit_ref: CommitRef, updated: Vec<UpdatedEntity>) -> CommitReceipt {
        CommitReceipt {
            commit_ref,
            durability_profile: self.capabilities.durability_profile,
            store_incarnation: self.capabilities.incarnation,
            updated,
            sealed_objects: Vec::new(),
        }
    }

    /// 当前 schema 每个 agent 只保存一个本地 branch；读取实际记录，不猜 branch。
    pub fn load_subject(
        &self,
        agent_id: EntityId,
    ) -> Result<(SubjectBranchHead, SubjectStep), ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction().map_err(storage_error)?;
        let (head, step) = read_subject(&tx, agent_id)?;
        tx.commit().map_err(storage_error)?;
        Ok((head, step))
    }

    /// 返回当前分支已提交的非 deferred 处置；接收库 ACK 只是此真相的镜像。
    pub fn event_disposition_commit(
        &self,
        agent_id: EntityId,
        event_id: EntityId,
    ) -> Result<Option<CommitRef>, ShenkoError> {
        #[derive(serde::Deserialize)]
        struct StepCommit {
            commit_ref: Option<CommitRef>,
        }

        let conn = self.ledger.conn.lock();
        let commit: Option<Option<CommitRef>> = conn
            .query_row(
                "WITH RECURSIVE lineage(branch_id, depth) AS (
                 SELECT h.branch_id, 0 FROM subject_branch_heads h WHERE h.agent_id=?1
                 UNION ALL
                 SELECT f.parent_branch_id, l.depth + 1
                 FROM subject_branch_forks f
                 JOIN lineage l ON f.branch_id = l.branch_id
                 WHERE l.depth < (SELECT COUNT(*) FROM subject_branch_forks)
             )
             SELECT s.data FROM subject_event_dispositions d
             JOIN lineage l ON l.branch_id=d.branch_id
             JOIN subject_steps s ON s.step_id=d.step_id
             WHERE d.event_id=?2
               AND NOT (d.disposition='\"deferred\"'
                        OR json_extract(d.disposition,'$.disposition')='deferred')
             ORDER BY l.depth ASC LIMIT 1",
                params![agent_id.to_string(), event_id.to_string()],
                |row| {
                    let data = row.get_ref(0)?.as_str().map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0, rusqlite::types::Type::Text, Box::new(error),
                        )
                    })?;
                    serde_json::from_str::<StepCommit>(data)
                        .map(|step| step.commit_ref)
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                0, rusqlite::types::Type::Text, Box::new(error),
                            )
                        })
                },
            )
            .optional()
            .map_err(storage_error)?;
        // Imported steps keep their immutable S1 reference. A source sequence
        // must never be combined with this receiver's unrelated ledger ID.
        match commit {
            None => Ok(None),
            Some(commit) => commit.map(Some).ok_or_else(|| {
                ShenkoError::storage("committed disposition has no authoritative step commit")
            }),
        }
    }

    /// The nearest deferral recorded on this lineage for each named event:
    /// the step that deferred it and the reason it gave. A deferred event
    /// comes back looking exactly like new input; this is what lets the
    /// subject be told it has seen it before.
    pub fn prior_deferrals(
        &self,
        agent_id: EntityId,
        event_ids: &[EntityId],
    ) -> Result<Vec<PriorDeferral>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "WITH RECURSIVE lineage(branch_id, depth) AS (
                 SELECT h.branch_id, 0 FROM subject_branch_heads h WHERE h.agent_id=?1
                 UNION ALL
                 SELECT f.parent_branch_id, l.depth + 1
                 FROM subject_branch_forks f
                 JOIN lineage l ON f.branch_id = l.branch_id
                 WHERE l.depth < (SELECT COUNT(*) FROM subject_branch_forks)
             )
             SELECT json_extract(s.data,'$.step_no'), json_extract(d.disposition,'$.reason')
             FROM subject_event_dispositions d
             JOIN lineage l ON l.branch_id=d.branch_id
             JOIN subject_steps s ON s.step_id=d.step_id
             WHERE d.event_id=?2
               AND (d.disposition='\"deferred\"'
                    OR json_extract(d.disposition,'$.disposition')='deferred')
             ORDER BY l.depth ASC LIMIT 1",
            )
            .map_err(storage_error)?;
        let mut found = Vec::new();
        for event_id in event_ids {
            let row = stmt
                .query_row(params![agent_id.to_string(), event_id.to_string()], |row| {
                    Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<String>>(1)?))
                })
                .optional()
                .map_err(storage_error)?;
            if let Some((step_no, reason)) = row {
                found.push(PriorDeferral {
                    event_id: *event_id,
                    step_no: step_no.and_then(|n| u64::try_from(n).ok()),
                    reason,
                });
            }
        }
        Ok(found)
    }

    /// Full nearest deferral dispositions on this lineage, preserving authored
    /// reason, priority and review_after (and decoding legacy bare `"deferred"`
    /// rows without inventing a reason).
    pub fn prior_deferral_dispositions(
        &self,
        agent_id: EntityId,
        event_ids: &[EntityId],
    ) -> Result<Vec<shenko_types::subject::EventDisposition>, ShenkoError> {
        use shenko_types::subject::{Disposition, EventDisposition};
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "WITH RECURSIVE lineage(branch_id, depth) AS (
                 SELECT h.branch_id, 0 FROM subject_branch_heads h WHERE h.agent_id=?1
                 UNION ALL
                 SELECT f.parent_branch_id, l.depth + 1
                 FROM subject_branch_forks f
                 JOIN lineage l ON f.branch_id = l.branch_id
                 WHERE l.depth < (SELECT COUNT(*) FROM subject_branch_forks)
             )
             SELECT d.disposition
             FROM subject_event_dispositions d
             JOIN lineage l ON l.branch_id=d.branch_id
             WHERE d.event_id=?2
               AND (d.disposition='\"deferred\"'
                    OR json_extract(d.disposition,'$.disposition')='deferred')
             ORDER BY l.depth ASC LIMIT 1",
            )
            .map_err(storage_error)?;
        let mut found = Vec::new();
        for event_id in event_ids {
            let raw: Option<String> = stmt
                .query_row(params![agent_id.to_string(), event_id.to_string()], |row| {
                    row.get(0)
                })
                .optional()
                .map_err(storage_error)?;
            let Some(raw) = raw else { continue };
            let disposition = if raw == "\"deferred\"" {
                EventDisposition {
                    event_id: *event_id,
                    disposition: Disposition::Deferred,
                    reason: None,
                    priority: None,
                    review_after: None,
                }
            } else {
                serde_json::from_str::<EventDisposition>(&raw)?
            };
            if disposition.disposition == Disposition::Deferred {
                found.push(disposition);
            }
        }
        Ok(found)
    }

    pub fn get_step(
        &self,
        branch_id: &BranchId,
        step_id: EntityId,
    ) -> Result<Option<SubjectStep>, ShenkoError> {
        read_step(&self.ledger.conn.lock(), branch_id, step_id)
    }

    /// Accepted S0 records, including retired attempts and steps preceding
    /// the current head. A CAS object without a committed step is not an S0.
    /// These existing records are the recovery source for transient usage;
    /// no second consumption table or new replicated fact is introduced.
    pub fn sealed_subject_steps(
        &self,
        branch_id: &BranchId,
    ) -> Result<Vec<SubjectStep>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut query = conn.prepare(
            "SELECT step_id,step_no,data FROM subject_steps
             WHERE branch_id=?1 AND json_extract(data,'$.input_plan_ref') IS NOT NULL
               AND NOT EXISTS(
                   SELECT 1 FROM subject_input_retirements r
                    WHERE r.step_id=subject_steps.step_id
                      AND r.digest=json_extract(subject_steps.data,'$.input_plan_ref.digest')
               )
             ORDER BY step_no,step_id",
        ).map_err(storage_error)?;
        let mut rows = query.query([branch_id.0.to_string()]).map_err(storage_error)?;
        let mut steps = Vec::new();
        while let Some(row) = rows.next().map_err(storage_error)? {
            let data = row.get_ref(2).map_err(storage_error)?.as_str().map_err(storage_error)?;
            let step: SubjectStep = serde_json::from_str(data)?;
            let id = row.get_ref(0).map_err(storage_error)?.as_str().map_err(storage_error)?;
            let number: u64 = row.get(1).map_err(storage_error)?;
            if step.branch_id != *branch_id || step.step_id.to_string() != id || step.step_no != number {
                return Err(ShenkoError::conflict("sealed subject step/index identity mismatch"));
            }
            steps.push(step);
        }
        Ok(steps)
    }

    /// Read the immutable genesis so bootstrap can prove that the reopened
    /// home manifest is the same object bound to this subject.
    pub fn get_subject_genesis(
        &self,
        agent_id: EntityId,
    ) -> Result<Option<SubjectGenesis>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let data: Option<String> = conn
            .query_row(
                "SELECT data FROM subject_genesis WHERE subject_id = ?1",
                [agent_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        data.map(|json| {
            serde_json::from_str(&json)
                .map(Some)
                .map_err(|error| ShenkoError::storage(format!("bad subject genesis: {error}")))
        })
        .transpose()
        .map(|value| value.flatten())
    }

    /// Project an explicit committed owner/provisioning grant for bootstrap.
    /// The owner row is authoritative; its CAS view is derived, so recovery
    /// needs no new fact or credential. A genesis or HTTP visit is not proof.
    pub fn get_bootstrap_owner_grant(
        &self,
        installation_id: EntityId,
    ) -> Result<Option<ObjectRef>, ShenkoError> {
        if let Some(grant) = self.owner_grant(installation_id).map_err(storage_error)? {
            let bytes = serde_json::to_vec(&grant).map_err(storage_error)?;
            let sealed = self.cas.seal_object(&bytes, "application/json", "config", "owner_grant", 1)
                .map_err(|error| {
                    self.close_external_writer();
                    storage_error(error)
                })?;
            return Ok(Some(sealed.object));
        }
        let conn = self.ledger.conn.lock();
        let data: Option<String> = conn
            .query_row(
                "SELECT data FROM bootstrap_records WHERE installation_id = ?1                  ORDER BY updated_commit_seq DESC, created_at DESC, bootstrap_id DESC LIMIT 1",
                [installation_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        let Some(data) = data else {
            return Ok(None);
        };
        let record: serde_json::Value = serde_json::from_str(&data)
            .map_err(|error| ShenkoError::storage(format!("bad bootstrap record: {error}")))?;
        let stored_installation = record
            .get("installation_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| ShenkoError::storage("bootstrap record has no installation_id"))?
            .parse::<EntityId>()
            .map_err(|_| ShenkoError::storage("invalid bootstrap installation_id"))?;
        if stored_installation != installation_id {
            return Err(ShenkoError::conflict(
                "bootstrap record installation binding mismatch",
            ));
        }
        match record.get("owner_grant_ref") {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(value) => serde_json::from_value(value.clone())
                .map(Some)
                .map_err(|error| ShenkoError::storage(format!("bad owner grant ref: {error}"))),
        }
    }

    /// 数据库错误不能冒充首次运行，否则会重复出生。
    pub fn get_existing_agent_id(&self) -> Result<Option<EntityId>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        // Replicated genesis rows are copied history, not this installation's
        // subject. Only the locally owned subject may answer "do we have one".
        read_local_subject_id(&conn, self.ledger.ledger_id())
    }

    /// Read the latest committed OperationRecord by id. X03.
    pub fn get_operation(
        &self,
        operation_id: shenko_types::ids::EntityId,
    ) -> Result<Option<shenko_types::operation::OperationRecord>, shenko_types::error::ShenkoError>
    {
        let conn = self.ledger.conn.lock();
        let data: Option<String> = conn
            .query_row(
                "SELECT data FROM operations WHERE operation_id = ?1",
                [operation_id.to_string()],
                |r| r.get(0),
            )
            .ok();
        drop(conn);
        match data {
            Some(json) => serde_json::from_str(&json).map(Some).map_err(|e| {
                shenko_types::error::ShenkoError::storage(format!("bad operation record: {e}"))
            }),
            None => Ok(None),
        }
    }
}

/// The same current schema is used by writable opens and by the retention
/// reader's private, empty schema catalogue. The latter never migrates the
/// inspected database or creates a Store/writer incarnation.
pub(crate) fn initialize_schema(conn: &Connection) -> Result<()> {
    crate::migrations::run_migrations(conn)?;
    conn.execute_batch(crate::authority::SCHEMA)?;
    conn.execute_batch(crate::native_evidence::SCHEMA)?;
    conn.execute_batch(crate::native_evidence_delivery::SCHEMA)?;
    conn.execute_batch(crate::local_installation::SCHEMA)?;
    conn.execute_batch(crate::local_model_health::SCHEMA)?;
    Ok(())
}

/// Give the file back once most of it is empty. Free pages are reused, so
/// this only runs after a history was rewritten into a smaller form.
fn return_free_space(conn: &Connection) -> Result<()> {
    let pragma = |name: &str| conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get::<_, i64>(0));
    let (free, pages, size) = (pragma("freelist_count")?, pragma("page_count")?, pragma("page_size")?);
    if free * size < 256 * 1024 * 1024 || free * 2 < pages { return Ok(()); }
    let started = std::time::Instant::now();
    // It needs room for a second copy. The database is complete without it.
    match conn.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);") {
        Ok(()) => info!(freed_bytes = free * size, elapsed_ms = started.elapsed().as_millis() as u64, "returned free database space"),
        Err(error) => tracing::warn!(%error, free_bytes = free * size, "the database keeps its free space"),
    }
    Ok(())
}

/// SQLite 升级日志模式所需的锁时可以绕过 busy handler。仅重试这一条
/// 幂等 PRAGMA，所有尝试共用开库预算，不重放迁移或上层启动操作。
pub(crate) fn enable_wal(conn: &Connection) -> Result<()> {
    use std::time::{Duration, Instant};

    const TIMEOUT: Duration = Duration::from_secs(5);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        conn.busy_timeout(deadline.saturating_duration_since(Instant::now()))?;
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Ok(()) => break,
            Err(error) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || !matches!(error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
                {
                    return Err(error).context("enable SQLite WAL at database open");
                }
                std::thread::sleep(remaining.min(Duration::from_millis(25)));
            }
        }
    }
    conn.busy_timeout(TIMEOUT)?;
    Ok(())
}

/// Apply required SQLite settings.
pub fn configure_sqlite(conn: &Connection) -> Result<()> {
    enable_wal(conn)?;
    conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
    Ok(())
}

/// Frozen S0 plan schemas this Store still reads and admits.
///
/// 13 adds the reconciliation docket (X11). A schema-12 plan is
/// the same sealed request without one, so it can never carry an
/// acknowledgement; old bytes keep their old meaning instead of
/// being reinterpreted or rewritten.
/// 15 adds a frozen child-provider routing table. Older plans have no table
/// semantics and continue only through their original provider binding.
/// 19 and 20 are 17 and 18 with every picture named as an object instead of
/// written out.
pub(crate) fn admitted_input_plan_schema(version: Option<u64>) -> bool {
    matches!(version, Some(12..=20))
}

/// The admitted action that commits the step after `head`.
pub(crate) fn step_commit_action(head: &SubjectBranchHead) -> EntityId {
    EntityId::derived("commit-admission-action-v1", step_successor_position_key(head).as_bytes())
}

fn step_successor_position_key(head: &SubjectBranchHead) -> String {
    format!(
        "branch/{}/successor/{}:{}",
        head.branch_id.0, head.committed_at.ledger_id, head.committed_at.seq.0
    )
}

pub(crate) fn storage_error(error: impl std::fmt::Display) -> ShenkoError {
    ShenkoError::storage(error.to_string())
}

/// Classify one commit failure.
///
/// A foreign-key violation alone does not distinguish a missing predecessor
/// from an invalid frozen delta. Preserve the actual SQLite diagnostic and
/// return an invalid-materialization error; recovery must not label it ordinary
/// catch-up debt. Missing predecessors established by read-condition checks
/// already have their own Conflict path. Other COMMIT errors remain Storage.
pub(crate) fn commit_error(error: rusqlite::Error) -> ShenkoError {
    if foreign_key_violation(&error) {
        ShenkoError::other(format!(
            "canonical materialization COMMIT failed foreign-key validation; predecessor absence or invalid delta is not classified: {error}"
        ))
    } else {
        storage_error(error)
    }
}

/// Whether a SQLite failure is a deferred foreign-key violation.
pub(crate) fn foreign_key_violation(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(failure, _) => {
            failure.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
        }
        _ => false,
    }
}

pub(crate) fn read_installation_binding(conn: &Connection) -> Result<InstallationBinding> {
    let ledger_id: String = conn.query_row(
        "SELECT ledger_id FROM ledger_identity WHERE singleton=1", [], |r| r.get(0),
    )?;
    let ledger_id: EntityId = ledger_id.parse()?;
    // subject_genesis is replicated history: a receiving installation can
    // retain its peer's genesis alongside its own. Only the subject this
    // installation actually owns binds the node's identity; foreign rows are
    // provenance, not candidates, and are never removed to satisfy this check.
    let subject = if let Some(agent_id) = read_local_subject_id(conn, ledger_id)? {
        let json: String = conn.query_row(
            "SELECT data FROM subject_genesis WHERE subject_id=?1",
            [agent_id.to_string()],
            |r| r.get(0),
        )?;
        let genesis: SubjectGenesis = serde_json::from_str(&json)?;
        ensure!(genesis.subject_id == agent_id, "subject genesis identity mismatch");
        let (head, _) = read_subject(conn, agent_id)?;
        Some(SubjectBinding {
            agent_id,
            branch_id: EntityId(head.branch_id.0),
            origin_proof: Digest::blake3(&serde_json::to_vec(&genesis)?),
        })
    } else {
        None
    };
    Ok(InstallationBinding { ledger_id, subject })
}

/// One staging attempt: copy the tuple,
/// validate the staged copy, read the requested facts, then confirm the live tuple
/// did not move during the read.
#[cfg(target_os = "linux")]
fn inspect_database_once<T>(
    db_path: &Path,
    read: &impl Fn(&Connection) -> Result<T>,
) -> Result<T> {
    let staging = tempfile::Builder::new()
        .prefix("shenko-inspect-")
        .tempdir()?;
    let staged = staging.path().join("inspect.db");
    let recorded = copy_stable_tuple(db_path, &staged)?;
    let mut conn = Connection::open_with_flags(
        &staged,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    {
        let check: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
        ensure!(check == "ok", "installation database failed integrity check: {check}");
    }
    let binding = {
        let tx = conn.transaction()?;
        let binding = read(&tx)?;
        tx.commit()?;
        binding
    };
    conn.close().map_err(|(_, error)| error)?;
    ensure!(
        unchanged_tuple(db_path, &recorded)?,
        "installation database changed during inspection"
    );
    Ok(binding)
}

/// The staged copy above depends on Linux-only primitives (fork, pipe2,
/// O_NOFOLLOW reads through a child fd, inode-bound signatures). Elsewhere
/// there is no equivalent that keeps the POSIX-lock and identity guarantees,
/// so inspection is refused outright instead of degrading to an unsafe copy.
#[cfg(not(target_os = "linux"))]
fn inspect_database_once<T>(
    _db_path: &Path,
    _read: &impl Fn(&Connection) -> Result<T>,
) -> Result<T> {
    anyhow::bail!(
        "staged installation inspection is not supported on this platform (requires Linux)"
    )
}

/// The subject this installation actually owns, if exactly one exists.
///
/// A replicated genesis keeps the ledger that created it, so a subject counts
/// as local when its genesis was committed here or its head has committed
/// local work (a takeover writes this installation's commits onto the adopted
/// branch head). A canonical S1 keeps the source head coordinate, so its
/// validated nonreplicated physical materialization receipt also establishes
/// this installation's subject. A successor CAS similarly leaves sealed
/// history untouched and records its own local materialization witness, valid
/// before the first S1. Imported source receipts satisfy none of
/// these conditions. Identity here grants no primary or dispatch authority.
/// More than one qualifying subject is an integrity error, never a coin flip.
pub(crate) fn read_local_subject_id(
    conn: &Connection,
    ledger_id: EntityId,
) -> Result<Option<EntityId>, ShenkoError> {
    let mut genesis_rows = conn.prepare(
        "SELECT subject_id, data FROM subject_genesis",
    )
    .map_err(storage_error)?;
    let rows = genesis_rows
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    let mut local: Vec<EntityId> = Vec::new();
    // Read-only installation inspection also admits pre-authority schemas;
    // absence of the local receipt table cannot manufacture a new binding.
    let has_materializations: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='control_materializations')",
        [], |row| row.get(0),
    ).map_err(storage_error)?;
    let has_successor_materializations: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='local_successor_materializations')",
        [], |row| row.get(0),
    ).map_err(storage_error)?;
    for (id, json) in rows {
        let agent_id: EntityId = id
            .parse()
            .map_err(|_| ShenkoError::storage("invalid stored agent_id"))?;
        let genesis: SubjectGenesis = serde_json::from_str(&json)?;
        if genesis.subject_id != agent_id {
            return Err(ShenkoError::conflict("subject genesis identity mismatch"));
        }
        let head_ledger: Option<String> = conn
            .query_row(
                "SELECT data FROM subject_branch_heads WHERE agent_id=?1",
                [agent_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        let head = head_ledger.map(|json| serde_json::from_str::<SubjectBranchHead>(&json)).transpose()?;
        let committed_here = head.as_ref().is_some_and(|head| head.committed_at.ledger_id == ledger_id);
        let applied_here = if has_materializations {
            locally_materialized_subject(conn, agent_id, ledger_id)?
        } else { false };
        let selected_here = genesis.created_commit.ledger_id != ledger_id && !committed_here && !applied_here
            && has_successor_materializations
            && head.as_ref().map(|head| crate::activation::locally_materialized_successor(conn, ledger_id, head))
                .transpose()?.unwrap_or(false);
        if genesis.created_commit.ledger_id == ledger_id || committed_here || applied_here || selected_here {
            local.push(agent_id);
        }
    }
    match local.len() {
        0 => Ok(None),
        1 => Ok(local.pop()),
        _ => Err(ShenkoError::conflict(
            "installation has more than one local subject",
        )),
    }
}

fn locally_materialized_subject(conn: &Connection, subject: EntityId, ledger: EntityId) -> Result<bool, ShenkoError> {
    // Slot copies retain their predecessor writer's immutable receipts. Only
    // this ledger's newest physical receipt can establish local identity.
    let raw: Option<String> = conn.query_row(
        "SELECT data FROM control_materializations WHERE json_extract(data,'$.admission.subject_id')=?1
         AND json_extract(data,'$.committed_at.ledger_id')=?2
         ORDER BY updated_commit_seq DESC LIMIT 1", [subject.to_string(), ledger.to_string()], |row| row.get(0),
    ).optional().map_err(storage_error)?;
    let Some(raw) = raw else { return Ok(false); };
    let receipt: serde_json::Value = serde_json::from_str(&raw)?;
    let admission: shenko_types::authority::CommitAdmission = serde_json::from_value(receipt["admission"].clone())?;
    let physical: CommitRef = serde_json::from_value(receipt["committed_at"].clone())?;
    let committed: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM commit_log WHERE ledger_id=?1 AND seq=?2)",
        params![physical.ledger_id.to_string(), i64::try_from(physical.seq.0).map_err(storage_error)?],
        |row| row.get(0),
    ).map_err(storage_error)?;
    if admission.subject_id != subject || physical.ledger_id != ledger || !committed
        || !crate::authority::admission_materialized(conn, &admission)?
        || !crate::authority::admission_applied(conn, &admission)?
    {
        return Err(ShenkoError::conflict("installation subject lacks its exact local control application receipt"));
    }
    Ok(true)
}

#[cfg(target_os = "linux")]
fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

/// Inode-bound signature of one live SQLite tuple member. Path-level checks
/// return None when the member is absent; anything that is not a plain
/// regular file is rejected rather than followed. Nanosecond timestamps and
/// ctime keep a same-second checkpoint/WAL-reset or a rename swap-back from
/// looking identical.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
struct MemberSig {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
}

#[cfg(target_os = "linux")]
fn member_sig(meta: &std::fs::Metadata) -> MemberSig {
    use std::os::unix::fs::MetadataExt;
    MemberSig {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime: meta.mtime(),
        mtime_ns: meta.mtime_nsec(),
        ctime: meta.ctime(),
        ctime_ns: meta.ctime_nsec(),
    }
}

#[cfg(target_os = "linux")]
fn tuple_signature(path: &Path) -> Result<Option<MemberSig>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.is_file() && !meta.file_type().is_symlink(),
                "installation database member is not a regular file: {}",
                path.display()
            );
            Ok(Some(member_sig(&meta)))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Report the copy child writes back over the pipe.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
#[repr(C)]
struct CopyReport {
    /// 0 = copied successfully; anything else is the child's errno.
    status: i32,
    errno: i32,
    /// fstat of the fd actually opened (inode-bound, before copy).
    before: MemberSig,
    /// fstat of the same fd after the copy.
    after: MemberSig,
    /// Bytes copied through that fd.
    copied: u64,
}

// Runs in the forked child only. Async-signal-safe by construction: every
// call is a libc syscall on preallocated stack data and inherited fds — no
// allocator, lock, formatting, panic or destructor path may run here.
#[cfg(target_os = "linux")]
#[inline]
unsafe fn copy_child_errno(report: &mut CopyReport) {
    unsafe {
        report.status = 1;
        report.errno = *libc::__errno_location();
    }
}

#[cfg(target_os = "linux")]
unsafe fn copy_child_body(
    path_ptr: *const libc::c_char,
    out_fd: libc::c_int,
    report_fd: libc::c_int,
) -> ! {
    unsafe {
        let mut report: CopyReport = std::mem::zeroed();
        let fd = libc::open(path_ptr, libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
        if fd < 0 {
            copy_child_errno(&mut report);
        } else {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut st) < 0 {
                copy_child_errno(&mut report);
            } else if st.st_mode & libc::S_IFMT != libc::S_IFREG {
                report.status = 1;
                report.errno = libc::EINVAL;
            } else {
                report.before = MemberSig {
                    dev: st.st_dev as u64,
                    ino: st.st_ino as u64,
                    len: st.st_size as u64,
                    mtime: st.st_mtime as i64,
                    mtime_ns: st.st_mtime_nsec as i64,
                    ctime: st.st_ctime as i64,
                    ctime_ns: st.st_ctime_nsec as i64,
                };
                let mut buf = [0u8; 65536];
                loop {
                    let n = libc::read(fd, buf.as_mut_ptr().cast(), buf.len());
                    if n == 0 {
                        break;
                    }
                    if n < 0 {
                        if *libc::__errno_location() == libc::EINTR {
                            continue;
                        }
                        copy_child_errno(&mut report);
                        break;
                    }
                    let mut off = 0usize;
                    let mut done = true;
                    while off < n as usize {
                        let w = libc::write(out_fd, buf[off..].as_ptr().cast(), n as usize - off);
                        if w < 0 {
                            if *libc::__errno_location() == libc::EINTR {
                                continue;
                            }
                            copy_child_errno(&mut report);
                            done = false;
                            break;
                        }
                        off += w as usize;
                        report.copied += w as u64;
                    }
                    if !done || report.status != 0 {
                        break;
                    }
                }
                let mut st2: libc::stat = std::mem::zeroed();
                if report.status == 0 {
                    if libc::fstat(fd, &mut st2) < 0 {
                        copy_child_errno(&mut report);
                    } else {
                        report.after = MemberSig {
                            dev: st2.st_dev as u64,
                            ino: st2.st_ino as u64,
                            len: st2.st_size as u64,
                            mtime: st2.st_mtime as i64,
                            mtime_ns: st2.st_mtime_nsec as i64,
                            ctime: st2.st_ctime as i64,
                            ctime_ns: st2.st_ctime_nsec as i64,
                        };
                    }
                }
            }
            libc::close(fd);
        }
        // Best-effort report delivery; the parent reaps regardless.
        let bytes = std::slice::from_raw_parts(
            (&report as *const CopyReport).cast::<u8>(),
            std::mem::size_of::<CopyReport>(),
        );
        let mut off = 0usize;
        while off < bytes.len() {
            let w = libc::write(report_fd, bytes[off..].as_ptr().cast(), bytes.len() - off);
            if w < 0 {
                if *libc::__errno_location() == libc::EINTR {
                    continue;
                }
                break;
            }
            off += w as usize;
        }
        libc::_exit(0);
    }
}

/// Copy `src` into `dst` and return the inode-bound signature of the member
/// actually read. This process never opens or closes the live db inode: a
/// close here would release every POSIX lock held on that inode by any fd of
/// this process (SQLite's documented independent-close hazard). A forked
/// child does open(O_NOFOLLOW), fstat, read-through-the-same-fd, fstat-again
/// and reports the real fd signatures over a pipe; the parent only reaps,
/// reads the report and compares. Failure or unverifiable input is an honest
/// error, never a fabricated signature.
#[cfg(target_os = "linux")]
fn copy_member(src: &Path, dst: &Path, admitted: MemberSig) -> Result<MemberSig> {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};
    let src_c = std::ffi::CString::new(src.as_os_str().as_bytes())
        .context("database path contains NUL")?;
    let output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    let mut pipe = [0 as libc::c_int; 2];
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error()).context("create copy report pipe");
    }
    // Parent owns both pipe fds as Files for RAII close; the child inherits
    // raw descriptors by number.
    let (read_end, write_end) = unsafe {
        (
            std::fs::File::from_raw_fd(pipe[0]),
            std::fs::File::from_raw_fd(pipe[1]),
        )
    };
    let out_fd = output.as_raw_fd();
    let report_fd = write_end.as_raw_fd();
    let src_ptr = src_c.into_raw();
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        unsafe { drop(std::ffi::CString::from_raw(src_ptr)) };
        return Err(std::io::Error::last_os_error()).context("fork snapshot copy child");
    }
    if pid == 0 {
        // Child: only async-signal-safe libc work below.
        unsafe { copy_child_body(src_ptr, out_fd, report_fd) }
    }
    unsafe { drop(std::ffi::CString::from_raw(src_ptr)) };
    drop(write_end); // parent no longer holds the report write end
    // Reap deterministically; report read comes after so a killed/errored
    // child can never wedge this call on a missing report.
    let mut status: libc::c_int = 0;
    loop {
        let r = unsafe { libc::waitpid(pid, &mut status, 0) };
        if r == pid {
            break;
        }
        if r < 0 && unsafe { *libc::__errno_location() } == libc::EINTR {
            continue;
        }
        return Err(std::io::Error::last_os_error()).context("reap snapshot copy child");
    }
    ensure!(
        libc::WIFEXITED(status),
        "snapshot copy child did not exit cleanly"
    );
    let mut buf = std::mem::MaybeUninit::<CopyReport>::uninit();
    let mut read_end = read_end;
    read_end
        .read_exact(unsafe {
            std::slice::from_raw_parts_mut(
                buf.as_mut_ptr().cast::<u8>(),
                std::mem::size_of::<CopyReport>(),
            )
        })
        .context("snapshot copy child report is incomplete")?;
    let report = unsafe { buf.assume_init() };
    ensure!(
        report.status == 0,
        "snapshot copy child failed (errno {})",
        report.errno
    );
    ensure!(
        report.before == report.after,
        "live database member changed while its fd was being copied"
    );
    ensure!(
        report.before == admitted,
        "live database member no longer matches the admitted identity \
         (the path was swapped between inspection and open)"
    );
    ensure!(
        report.copied == admitted.len,
        "snapshot copied {} bytes, expected {}",
        report.copied,
        admitted.len
    );
    ensure!(
        output.metadata()?.len() == admitted.len,
        "staged database copy length mismatch"
    );
    Ok(report.before)
}

/// Stage a consistent copy of the db tuple (main, -journal, -wal) under
/// `staged` and return the live signatures captured during the copy. -shm is
/// derived and never copied; the staged reader rebuilds it.
#[cfg(target_os = "linux")]
fn copy_stable_tuple(
    db_path: &Path,
    staged: &Path,
) -> Result<Vec<Option<MemberSig>>> {
    let mut signatures = Vec::with_capacity(3);
    for suffix in ["", "-journal", "-wal"] {
        let live = sidecar_path(db_path, suffix);
        let Some(before) = tuple_signature(&live)? else {
            signatures.push(None);
            continue;
        };
        let dst = sidecar_path(staged, suffix);
        let copied = copy_member(&live, &dst, before)?;
        ensure!(
            copied == before,
            "installation database member changed during inspection copy"
        );
        signatures.push(Some(before));
    }
    Ok(signatures)
}

/// True when the live tuple still matches the signatures captured at copy.
#[cfg(target_os = "linux")]
fn unchanged_tuple(db_path: &Path, recorded: &[Option<MemberSig>]) -> Result<bool> {
    for (suffix, recorded_sig) in ["", "-journal", "-wal"].iter().zip(recorded.iter()) {
        if &tuple_signature(&sidecar_path(db_path, suffix))? != recorded_sig {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn read_subject(
    conn: &Connection,
    agent_id: EntityId,
) -> Result<(SubjectBranchHead, SubjectStep), ShenkoError> {
    let head = read_subject_head(conn, agent_id)?;
    let mut step = next_step_record(conn, &head)?;
    retire_input_plan(conn, &mut step)?;
    Ok((head, step))
}

/// The head, checked against its next step. An action of a child compares only
/// this. Asking also whether the input plan of that step was retired would
/// freeze every retirement of the installation into the plan of the action.
pub(crate) fn read_subject_head(conn: &Connection, agent_id: EntityId) -> Result<SubjectBranchHead, ShenkoError> {
    let json: String = conn.query_row(
        "SELECT data FROM subject_branch_heads WHERE agent_id=?1",
        [agent_id.to_string()], |r| r.get(0),
    ).map_err(storage_error)?;
    let head: SubjectBranchHead = serde_json::from_str(&json)?;
    if head.agent_id != agent_id {
        return Err(ShenkoError::conflict("stored head identity mismatch"));
    }
    let head = checked_head_mode(conn, &head, false)?;
    if head.mode == SubjectMode::Paused {
        crate::runtime_boundary::validate_paused_head(conn, &head)?;
    }
    next_step_record(conn, &head)?;
    Ok(head)
}

fn next_step_record(conn: &Connection, head: &SubjectBranchHead) -> Result<SubjectStep, ShenkoError> {
    let step = read_step_record(conn, &head.branch_id, head.next_step_id)?.ok_or_else(|| {
        ShenkoError::not_found("head.next_step_id has no stored successor; recovery required")
    })?;
    validate_step_binding(head, &step)?;
    Ok(step)
}

pub(crate) fn read_step(
    conn: &Connection,
    branch: &BranchId,
    id: EntityId,
) -> Result<Option<SubjectStep>, ShenkoError> {
    let Some(mut step) = read_step_record(conn, branch, id)? else { return Ok(None); };
    retire_input_plan(conn, &mut step)?;
    Ok(Some(step))
}

fn read_step_record(
    conn: &Connection,
    branch: &BranchId,
    id: EntityId,
) -> Result<Option<SubjectStep>, ShenkoError> {
    let json: Option<String> = conn
        .query_row(
            "SELECT data FROM subject_steps WHERE step_id=?1 AND branch_id=?2",
            params![id.to_string(), branch.0.to_string()],
            |r| r.get(0),
        )
        .optional()
        .map_err(storage_error)?;
    json.map(|json| serde_json::from_str(&json).map_err(ShenkoError::from)).transpose()
}

fn retire_input_plan(conn: &Connection, step: &mut SubjectStep) -> Result<(), ShenkoError> {
    let retired: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM subject_input_retirements WHERE step_id=?1 AND digest=?2)",
        params![step.step_id.to_string(), step.input_plan_ref.as_ref().map(|object| object.digest.0.clone())],
        |row| row.get(0),
    ).map_err(storage_error)?;
    if retired { step.input_plan_ref = None; }
    Ok(())
}

pub(crate) fn checked_head(
    conn: &Connection,
    expected: &SubjectBranchHead,
) -> Result<SubjectBranchHead, ShenkoError> {
    checked_head_mode(conn, expected, true)
}

pub(crate) fn checked_head_mode(
    conn: &Connection,
    expected: &SubjectBranchHead,
    require_active: bool,
) -> Result<SubjectBranchHead, ShenkoError> {
    let row: Option<(String, i64, String)> = conn.query_row(
        "SELECT data, record_revision, next_step_id FROM subject_branch_heads WHERE agent_id=?1 AND branch_id=?2",
        params![expected.agent_id.to_string(), expected.branch_id.0.to_string()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional().map_err(storage_error)?;
    let (json, revision, next) =
        row.ok_or_else(|| ShenkoError::conflict("branch head not found"))?;
    let head: SubjectBranchHead = serde_json::from_str(&json)?;
    if head.agent_id != expected.agent_id
        || head.branch_id != expected.branch_id
        || head.record_revision != expected.record_revision
        || revision as u64 != head.record_revision.0
        || next != head.next_step_id.to_string()
        || head.next_step_id != expected.next_step_id
        || head.committed_at != expected.committed_at
        || head.committed_step_no != expected.committed_step_no
        || head.committed_step_id != expected.committed_step_id
        || head.controller_epoch != expected.controller_epoch
        || head.software_generation != expected.software_generation
        || head.mode != expected.mode
        || (require_active && head.mode != SubjectMode::Active)
    {
        return Err(ShenkoError::conflict(
            "stale/inactive branch head or controller",
        ));
    }
    Ok(head)
}

pub(crate) fn validate_step_binding(
    head: &SubjectBranchHead,
    step: &SubjectStep,
) -> Result<(), ShenkoError> {
    if step.step_id != head.next_step_id
        || step.branch_id != head.branch_id
        || step.step_no != head.committed_step_no + 1
        || step.expected_parent_commit != head.committed_at
        || step.controller_epoch != head.controller_epoch
        || step.software_generation != head.software_generation
    {
        return Err(ShenkoError::conflict(
            "step does not match registered head/parent/epoch",
        ));
    }
    Ok(())
}

pub(crate) fn insert_step(
    tx: &rusqlite::Transaction<'_>,
    step: &SubjectStep,
    seq: u64,
) -> Result<(), ShenkoError> {
    let state = serde_json::to_value(step.state)?
        .as_str()
        .unwrap()
        .to_owned();
    tx.execute("INSERT INTO subject_steps (step_id, branch_id, step_no, state, record_revision, data, updated_commit_seq) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![step.step_id.to_string(), step.branch_id.0.to_string(), step.step_no as i64, state,
            step.record_revision.0 as i64, serde_json::to_string(step)?, seq as i64]).map_err(storage_error)?;
    Ok(())
}

fn update_step(
    tx: &rusqlite::Transaction<'_>,
    step: &SubjectStep,
    expected: RecordRevision,
    seq: u64,
) -> Result<(), ShenkoError> {
    let state = serde_json::to_value(step.state)?
        .as_str()
        .unwrap()
        .to_owned();
    let changed = tx.execute("UPDATE subject_steps SET state=?1, record_revision=?2, data=?3, updated_commit_seq=?4 WHERE step_id=?5 AND branch_id=?6 AND record_revision=?7",
        params![state, step.record_revision.0 as i64, serde_json::to_string(step)?, seq as i64,
            step.step_id.to_string(), step.branch_id.0.to_string(), expected.0 as i64]).map_err(storage_error)?;
    if changed != 1 {
        return Err(ShenkoError::conflict("stale subject step"));
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod staged_inspection_tests {
    //! Native copy/inspection behavior against real SQLite file tuples. No
    //! wrappers: these call the private helpers directly so a copied snapshot
    //! can never be mistaken for a live binding.
    use super::*;
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;
    use anyhow::{Context, Result, ensure};
    use rusqlite::Connection;

    fn reap(pid: libc::pid_t) -> std::io::Result<libc::c_int> {
        let mut status: libc::c_int = 0;
        loop {
            let r = unsafe { libc::waitpid(pid, &mut status, 0) };
            if r == pid {
                return Ok(status);
            }
            if r < 0 && unsafe { *libc::__errno_location() } == libc::EINTR {
                continue;
            }
            return Err(std::io::Error::last_os_error());
        }
    }

    /// Exit 0 when an exclusive whole-file POSIX lock on `path` can be taken
    /// right now in a *different* process, 3 when a held lock blocks it.
    /// Called only in the forked probe child; libc syscalls on stack data.
    unsafe fn probe_lock(path_ptr: *const libc::c_char) -> ! {
        unsafe {
            let fd = libc::open(path_ptr, libc::O_RDWR | libc::O_CLOEXEC);
            if fd < 0 {
                libc::_exit(4);
            }
            let mut fl: libc::flock = std::mem::zeroed();
            fl.l_type = libc::F_WRLCK as _;
            fl.l_whence = libc::SEEK_SET as _;
            let rc = libc::fcntl(fd, libc::F_SETLK, &fl);
            if rc == 0 {
            libc::_exit(0);
            }
            let err = *libc::__errno_location();
            libc::_exit(if err == libc::EACCES || err == libc::EAGAIN { 3 } else { 5 });
        }
    }

    fn lock_blocked(path: &std::ffi::CString) -> Result<bool> {
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(std::io::Error::last_os_error()).context("fork lock probe");
        }
        if pid == 0 {
            unsafe { probe_lock(path.as_ptr()) }
        }
        let status = reap(pid)?;
        ensure!(libc::WIFEXITED(status), "lock probe died");
        match libc::WEXITSTATUS(status) {
            0 => Ok(false),
            3 => Ok(true),
            other => anyhow::bail!("lock probe failed to open ({other})"),
        }
    }

    /// A subject at work writes all the time, and its own identity must still
    /// be readable: every shell and tool call asks for it.
    #[test]
    fn the_identity_of_the_open_database_is_readable_while_it_is_written() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("shenko.db");
        let store = Store::open(db.clone(), dir.path().join("cas"))?;
        let writer = Connection::open(&db)?;
        writer.busy_timeout(std::time::Duration::from_secs(5))?;
        writer.execute_batch("CREATE TABLE busy(v)")?;
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| -> Result<()> {
            let done = &done;
            let writing = scope.spawn(move || -> Result<()> {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    writer.execute("INSERT INTO busy VALUES(1)", [])?;
                }
                Ok(())
            });
            let read = (0..50).try_for_each(|_| {
                ensure!(store.installation_binding_at(&db)?.ledger_id == store.ledger.ledger_id(), "wrong identity");
                Ok(())
            });
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            writing.join().map_err(|_| anyhow::anyhow!("writer panicked"))??;
            read
        })
    }

    #[test]
    fn staged_inspection_preserves_locks_and_rejects_swapped_members() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("shenko.db");
        let store = Store::open(db.clone(), dir.path().join("cas"))?;

        // POSIX (fcntl) locks — the kind the independent-close hazard drops —
        // held by this process on the live db inode.
        let live = std::fs::File::options().read(true).write(true).open(&db)?;
        let mut fl: libc::flock = unsafe { std::mem::zeroed() };
        fl.l_type = libc::F_WRLCK as _;
        fl.l_whence = libc::SEEK_SET as _;
        if unsafe { libc::fcntl(live.as_raw_fd(), libc::F_SETLK, &fl) } < 0 {
            return Err(std::io::Error::last_os_error()).context("take live db lock");
        }
        let live_c = std::ffi::CString::new(db.as_os_str().as_bytes())?;
        assert!(lock_blocked(&live_c)?, "held lock must contend");
        let binding = Store::inspect_installation_binding(&db)?;
        assert_eq!(binding.ledger_id, store.ledger.ledger_id());
        // The forked copy must not have released this process's lock.
        assert!(lock_blocked(&live_c)?, "inspection dropped a live POSIX lock");
        drop(live);

        // An independent WAL tuple: sidecars are copied through the same
        // child-owned inode-bound path, not inferred from the main file.
        let extra = dir.path().join("extra.db");
        let conn = Connection::open(&extra)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE t(v);
             INSERT INTO t VALUES(1),(2),(3);",
        )?;
        let wal = sidecar_path(&extra, "-wal");
        assert!(wal.exists(), "live WAL sidecar must exist for tuple staging");
        let staged = dir.path().join("staged.db");
        let sigs = copy_stable_tuple(&extra, &staged)?;
        assert_eq!(sigs.len(), 3);
        assert!(sigs[0].is_some() && sigs[2].is_some(), "main+WAL must be staged");
        let mut copied = Vec::new();
        std::fs::File::open(&wal)?.read_to_end(&mut copied)?;
        drop(conn);

        // A symlink member is rejected, never followed.
        let link = dir.path().join("link.db");
        std::os::unix::fs::symlink(&extra, &link)?;
        assert!(tuple_signature(&link).is_err(), "symlink member must reject");

        // A same-length file with a different inode is not the admitted
        // member: the child reports what it actually opened and the parent
        // refuses to fabricate the admitted signature for it.
        let imposter = dir.path().join("imposter.db");
        std::fs::write(&imposter, &copied)?;
        let admitted = tuple_signature(&extra)?.unwrap();
        std::fs::rename(&imposter, &extra)?;
        let staged2 = dir.path().join("staged2.db");
        assert!(
            copy_member(&extra, &staged2, admitted).is_err(),
            "swapped inode must not pass as the admitted member"
        );
        Ok(())
    }
}

#[cfg(test)]
mod read_view_tests {
    use super::*;

    #[test]
    fn opening_wal_retries_a_writer_and_preserves_the_busy_error_at_timeout() -> Result<()> {
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir()?;
        let db = dir.path().join("shenko.db");
        let writer = Connection::open(&db)?;
        writer.execute_batch("PRAGMA journal_mode=DELETE; CREATE TABLE held(x); BEGIN IMMEDIATE;")?;
        let open = || Store::open(db.clone(), dir.path().join("cas"));
        let started = Instant::now();
        let error = open().err().context("held writer must prevent WAL transition")?;
        assert_eq!(error.downcast_ref::<rusqlite::Error>().and_then(|e| e.sqlite_error_code()),
            Some(rusqlite::ErrorCode::DatabaseBusy));
        assert!(started.elapsed() >= Duration::from_secs(5));
        assert!(writer.query_row("SELECT count(*) FROM sqlite_master WHERE name='ledger_identity'", [],
            |row| row.get::<_, i64>(0))? == 0);

        // 保持同一把写锁直到下一次开库，在短暂竞争后让切换和迁移完成。
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            writer.execute_batch("ROLLBACK")
        });
        let opened = open();
        release.join().map_err(|_| anyhow::anyhow!("writer panicked"))??;
        let store = opened?;
        assert!(store.capabilities.wal_mode);
        let timeout: i64 = store.ledger.conn.lock().query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
        assert_eq!(timeout, 5000);
        Ok(())
    }

    #[test]
    fn context_preparer_interrupts_only_its_private_history_transaction() -> Result<()> {
        use std::sync::atomic::AtomicBool;
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("store.db");
        let cas = dir.path().join("cas");
        let store = Arc::new(Store::open(db.clone(), cas.clone())?);
        let stop = Arc::new(AtomicBool::new(false));
        let check = Arc::clone(&stop);
        let reader = store.cancellable_history_view(move || check.load(Ordering::Acquire))?;
        let mut writer = store.ledger.conn.lock();
        let write = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        write.execute("INSERT INTO subject_dispatch_owner(singleton,owner) VALUES(1,'retained')", [])?;
        {
            let mut conn = reader.ledger.conn.lock();
            let tx = conn.transaction()?;
            // 先启动游标并取得一行，随后让 SQLite 在同一条语句中观察取消。
            let mut query = tx.prepare("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1000000) SELECT i FROM n")?;
            let mut rows = query.query([])?;
            assert!(rows.next()?.is_some());
            stop.store(true, Ordering::Release);
            let error = loop {
                match rows.next() {
                    Ok(Some(_)) => continue,
                    Ok(None) => anyhow::bail!("history scan ignored cancellation"),
                    Err(error) => break error,
                }
            };
            assert_eq!(error.sqlite_error_code(), Some(rusqlite::ErrorCode::OperationInterrupted));
        }
        assert!(reader.ledger.conn.lock().is_autocommit());
        drop(reader);
        write.commit()?;
        drop(writer);
        drop(store);
        let reopened = Store::open(db, cas)?;
        let owner: String = reopened.ledger.conn.lock().query_row(
            "SELECT owner FROM subject_dispatch_owner WHERE singleton=1", [], |row| row.get(0))?;
        assert_eq!(owner, "retained");
        Ok(())
    }

    #[test]
    fn display_reads_do_not_wait_for_the_writer_and_cannot_write() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-read-view-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
        let view = store.read_view();
        let write = "INSERT INTO subject_dispatch_owner(singleton,owner) VALUES(1,'x')";
        let count = |store: &Store| store.ledger.conn.lock()
            .query_row("SELECT count(*) FROM subject_dispatch_owner", [], |row| row.get::<_, i64>(0));

        // The writer holds its connection inside an open transaction.
        let mut conn = store.ledger.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(write, [])?;
        assert_eq!(count(&view)?, 0);
        tx.commit()?;
        drop(conn);
        assert_eq!(count(&view)?, 1);

        assert!(!view.ledger.writer_is_open());
        assert!(view.ledger.conn.lock().execute(write, []).is_err());
        drop((view, store));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
