//! Consistent recovery snapshots, archive streaming and content fingerprints.
//!
//! Public snapshot values remain owned by `cognition`; collection freezes one
//! SQLite view and archive writing verifies the originally selected payloads.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use rusqlite::{OptionalExtension, TransactionBehavior};

use shenko_types::ids::{EntityId, LedgerSeq};
use shenko_types::object::Digest;

use crate::cognition_archive::{
    CognitionDerivative, CognitionFileDescriptor, CognitionFileOrigin, CognitionGap,
    CognitionGitDescriptor, CognitionManifest, CognitionObjectDescriptor, CognitionRow,
    write_manifest, write_payload,
};
use crate::store::{Store, StorePublication};

use super::admission::{
    archive_membership_gaps, is_local_control_class, local_fact_classes, memory_intent_binding_gaps,
};
use super::files::{GitRefs, capture_git_history, capture_git_refs, collect_files, file_origin_name};
use super::rows::{TABLES, read_derivatives, read_table};
use super::{CognitionExport, CognitionReceipt, CognitionSnapshotOptions, db};

/// Everything one snapshot consists of.
struct Collected {
    rows: Vec<CognitionRow>,
    derivatives: Vec<CognitionDerivative>,
    objects: Vec<CognitionObjectDescriptor>,
    files: Vec<(CognitionFileDescriptor, PathBuf)>,
    file_origins: Vec<CognitionFileOrigin>,
    git_history: Option<CognitionGitDescriptor>,
    git_bundle: Option<Vec<u8>>,
    /// Symbolic HEAD and source refs: the Git part of the fingerprint.
    git_refs: Option<GitRefs>,
    gaps: Vec<CognitionGap>,
    agent_id: Option<EntityId>,
    high_water: LedgerSeq,
    snapshot_seq: Option<u64>,
}

/// What one fingerprint covered, cheap enough to read on every replication pass.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FingerprintStamp {
    memory_root: Option<PathBuf>,
    workspace_roots: Vec<PathBuf>,
    include_git_history: bool,
    local_boundary_preserved: bool,
    historical_controller_epoch: Option<u64>,
    historical_commit_seq: Option<u64>,
    /// Commits by any other connection to this database.
    data_version: i64,
    /// Rows changed through this Store's own connection.
    total_changes: u64,
    /// Path, kind, length, inode and times of every entry under the roots.
    files: blake3::Hash,
}

/// Longest reuse of one fingerprint. The stamp cannot see a CAS object that
/// appears or disappears without any row or file change, such as a manual
/// repair, so such a change shows within this bound.
const FINGERPRINT_MEMO_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(600);

impl FingerprintStamp {
    fn same_options(&self, other: &Self) -> bool {
        self.memory_root == other.memory_root
            && self.workspace_roots == other.workspace_roots
            && self.include_git_history == other.include_git_history
            && self.local_boundary_preserved == other.local_boundary_preserved
            && self.historical_controller_epoch == other.historical_controller_epoch
            && self.historical_commit_seq == other.historical_commit_seq
    }
}

/// Distinct option sets remembered at once (the report plus a few peers).
const FINGERPRINT_MEMO_SLOTS: usize = 8;

/// Rows, derivatives, retired roots, local subject, commit high water and
/// allocated export order of one snapshot read.
type SnapshotRead = (Vec<CognitionRow>, Vec<CognitionDerivative>, BTreeSet<PathBuf>, Option<EntityId>, LedgerSeq, Option<u64>);

pub(crate) struct FingerprintMemo {
    stamp: FingerprintStamp,
    computed_at: std::time::Instant,
    fingerprint: Digest,
    high_water: LedgerSeq,
}

/// Hash every entry's metadata under `root`, `.git` included, without reading
/// file contents. Unreadable entries contribute their error, so a later
/// recovery of the entry still changes the stamp.
fn stamp_tree(root: &std::path::Path, hasher: &mut blake3::Hasher) {
    use std::os::unix::fs::MetadataExt;
    hasher.update(root.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        hasher.update(path.as_os_str().as_encoded_bytes());
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                for value in [meta.mode() as i64, meta.len() as i64, meta.ino() as i64,
                    meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec()] {
                    hasher.update(&value.to_le_bytes());
                }
                if meta.is_dir() {
                    match std::fs::read_dir(&path) {
                        Ok(entries) => {
                            let mut children: Vec<PathBuf> = entries
                                .map(|entry| entry.map(|entry| entry.path()))
                                .collect::<std::io::Result<_>>()
                                .unwrap_or_else(|error| {
                                    hasher.update(error.to_string().as_bytes());
                                    Vec::new()
                                });
                            children.sort_unstable_by(|a, b| b.cmp(a));
                            stack.extend(children);
                        }
                        Err(error) => { hasher.update(error.to_string().as_bytes()); }
                    }
                }
            }
            Err(error) => { hasher.update(error.to_string().as_bytes()); }
        }
        hasher.update(b"\n");
    }
}

impl CognitionExport {
    /// Stream this snapshot as an archive.
    ///
    /// The snapshot is not rebuilt: the manifest, the fingerprint and the
    /// closure were computed once, and every payload is verified against the
    /// manifest while it is written. A payload that changed in between stops
    /// the transfer instead of shipping bytes that do not match the
    /// fingerprint.
    pub fn write_archive<W: Write>(&self, mut writer: W) -> Result<CognitionReceipt> {
        write_manifest(&mut writer, &self.manifest)?;
        for (index, descriptor) in self.manifest.objects.iter().enumerate() {
            let bytes = self.cas.read_object(&descriptor.digest)?;
            ensure!(
                bytes.len() as u64 == descriptor.bytes
                    && Digest::blake3(&bytes) == descriptor.digest,
                "the exported object {} no longer matches the snapshot",
                descriptor.digest
            );
            write_payload(
                &mut writer,
                "object",
                &[index.to_string(), bytes.len().to_string()],
                &bytes,
            )?;
        }
        for (index, (descriptor, path)) in self.files.iter().enumerate() {
            let bytes = fs::read(path)
                .with_context(|| format!("read the exported file {}", path.display()))?;
            ensure!(
                Digest::blake3(&bytes) == descriptor.digest,
                "the exported file {} changed after the snapshot was taken",
                descriptor.path
            );
            write_payload(
                &mut writer,
                "file",
                &[index.to_string(), bytes.len().to_string()],
                &bytes,
            )?;
        }
        if let (Some(descriptor), Some(bytes)) =
            (self.manifest.git_history.as_ref(), self.git_bundle.as_ref())
        {
            ensure!(
                bytes.len() as u64 == descriptor.bytes
                    && Digest::blake3(&bytes) == descriptor.digest,
                "the exported memory history no longer matches the snapshot"
            );
            write_payload(&mut writer, "git", &[bytes.len().to_string()], bytes)?;
        }
        writer.flush()?;
        Ok(CognitionReceipt {
            fingerprint: self.manifest.fingerprint.clone(),
            high_water: self.manifest.high_water,
            rows: self.manifest.rows.len(),
            objects: self.manifest.objects.len(),
            files: self.manifest.files.len(),
            gaps: self.manifest.gaps.clone(),
            complete: self.manifest.blocking_gaps().is_empty(),
            exported_at: self.manifest.created_at,
        })
    }
}


impl Store {
    /// Export the recovery snapshot of this store.
    ///
    /// The facts come from one consistent read snapshot. The CAS closure is
    /// verified object by object, recursively: every referenced object must
    /// exist and must hash to its digest, otherwise the snapshot is
    /// incomplete and cannot be claimed recoverable.
    pub fn export_cognition(&self, options: &CognitionSnapshotOptions) -> Result<CognitionExport> {
        self.export_cognition_with_gate(options, None)
    }

    /// [`Store::export_cognition`] with an optional cancellation/deadline gate
    /// on the CAS closure traversal. Snapshot order is reserved with the SQL
    /// view. Cancellation may leave a gap, never an archive or peer receipt.
    pub fn export_cognition_with_gate(
        &self,
        options: &CognitionSnapshotOptions,
        gate: Option<&crate::roots::ClosureGate<'_>>,
    ) -> Result<CognitionExport> {
        if let Some(gate) = gate { gate.check_cancelled()?; }
        let publication = Arc::new(crate::timing::measure("snapshot.cas_publication_wait", || self.snapshot_lease(gate))?);
        self.export_cognition_owned(options, publication, None, gate)
    }

    fn snapshot_lease(&self, gate: Option<&crate::roots::ClosureGate<'_>>) -> Result<crate::roots::CasWriteLease> {
        match gate {
            Some(_) => crate::roots::CasWriteLease::acquire_gated(self.cas.base(), gate),
            None => self.ledger.acquire_cas_publication().map_err(Into::into),
        }
    }

    /// The caller acquires publication before its original physical permit.
    /// The result shares that lease until the last archive read and Drop.
    pub fn export_cognition_under(&self, options: &CognitionSnapshotOptions,
        publication: &StorePublication,
        permit: Option<&shenko_types::installation::InstallationPermit>) -> Result<CognitionExport> {
        let publication = publication.retain_cas(&self.cas)?;
        self.export_cognition_owned(options, publication, permit, None)
    }

    fn export_cognition_owned(&self, options: &CognitionSnapshotOptions,
        publication: Arc<crate::roots::CasWriteLease>,
        permit: Option<&shenko_types::installation::InstallationPermit>,
        gate: Option<&crate::roots::ClosureGate<'_>>) -> Result<CognitionExport> {
        let collected = self.collect_snapshot(options, true, true, permit, gate)?;
        let fingerprint = fingerprint_of(&collected);
        let source_snapshot_seq = collected
            .snapshot_seq
            .ok_or_else(|| anyhow!("cognition export did not allocate its durable order"))?;
        let files: Vec<CognitionFileDescriptor> = collected
            .files
            .iter()
            .map(|(descriptor, _)| descriptor.clone())
            .collect();
        let git_history = collected.git_history.clone();
        let manifest = CognitionManifest {
            schema: crate::cognition_archive::ARCHIVE_SCHEMA,
            fact_classes: local_fact_classes(options.local_boundary_preserved),
            fingerprint,
            source_ledger_id: self.ledger.ledger_id(),
            source_incarnation: self.capabilities.incarnation,
            source_snapshot_seq,
            agent_id: collected.agent_id,
            created_at: chrono::Utc::now(),
            high_water: collected.high_water,
            rows: collected.rows,
            derivatives: collected.derivatives,
            objects: collected.objects,
            file_origins: collected.file_origins,
            files,
            git_history,
            gaps: collected.gaps,
        };
        crate::cognition_archive::validate_manifest_schema(&manifest)?;
        if let Some(gate) = gate { gate.check_cancelled()?; }
        Ok(CognitionExport {
            manifest,
            cas: Arc::clone(&self.cas),
            files: collected.files,
            git_bundle: collected.git_bundle,
            _publication: publication,
        })
    }

    /// Write the recovery snapshot as a streamable archive.
    ///
    /// When a peer is given, the export is recorded for that peer: the peer
    /// now holds this snapshot, but it is not yet verified recoverable.
    pub fn write_cognition_archive<W: Write>(
        &self,
        options: &CognitionSnapshotOptions,
        peer_id: Option<EntityId>,
        mut writer: W,
    ) -> Result<CognitionReceipt> {
        let export = self.export_cognition(options)?;
        let receipt = export.write_archive(&mut writer)?;
        if let Some(peer_id) = peer_id {
            self.note_cognition_export(peer_id, &receipt)?;
        }
        Ok(receipt)
    }

    /// Fingerprint of the snapshot this store currently holds.
    ///
    /// The fingerprint covers the replicated facts, the verified object
    /// closure and the memory files, so a memory or identity change is
    /// visible even when the ledger sequence did not move.
    ///
    /// A fingerprint is recomputed only when something it covers may have
    /// changed: a row write on this connection, a commit by any other
    /// connection, or any file or directory entry under the covered roots
    /// (Git refs included). CAS objects are immutable by digest; an object
    /// that appears or disappears with no row or file change is seen once the
    /// memo is ten minutes old, and every export re-verifies what it sends.
    pub fn cognition_fingerprint(
        &self,
        options: &CognitionSnapshotOptions,
    ) -> Result<(Digest, LedgerSeq)> {
        self.cognition_fingerprint_with_gate(options, None)
    }

    /// [`Store::cognition_fingerprint`] with an optional cancellation/deadline
    /// gate on the CAS closure traversal. A gated stop returns `Err` and
    /// leaves the fingerprint memo untouched, so the next call recomputes.
    pub fn cognition_fingerprint_with_gate(
        &self,
        options: &CognitionSnapshotOptions,
        gate: Option<&crate::roots::ClosureGate<'_>>,
    ) -> Result<(Digest, LedgerSeq)> {
        if let Some(gate) = gate { gate.check_cancelled()?; }
        let _publication = self.snapshot_lease(gate)?;
        // Taken before collecting: a change after this point differs next time.
        let stamp = self.fingerprint_stamp(options)?;
        if let Some(memo) = self.cognition_fingerprint_memo.lock().iter()
            .find(|memo| memo.stamp == stamp && memo.computed_at.elapsed() < FINGERPRINT_MEMO_MAX_AGE)
        {
            if let Some(gate) = gate { gate.check_cancelled()?; }
            return Ok((memo.fingerprint.clone(), memo.high_water));
        }
        // Durable layer: a new Store over an unchanged database and CAS must
        // reuse the verified fingerprint instead of re-reading the whole
        // closure. The durable state uses only connection-independent
        // counters, so it survives every incarnation.
        let (durable_state, hit) = super::fingerprint::check(self, options, &stamp.files)?;
        if let Some(hit) = hit {
            self.remember_fingerprint(stamp, hit.0.clone(), hit.1);
            if let Some(gate) = gate { gate.check_cancelled()?; }
            return Ok(hit);
        }
        let collected = self.collect_snapshot(options, false, false, None, gate)?;
        let fingerprint = fingerprint_of(&collected);
        let high_water = collected.high_water;
        if let Some(gate) = gate { gate.check_cancelled()?; }
        self.remember_fingerprint(stamp, fingerprint.clone(), high_water);
        // Best effort: a failed durable record only makes the next pass cold.
        super::fingerprint::record(self, &durable_state, &fingerprint, high_water);
        Ok((fingerprint, high_water))
    }

    /// Remember one fingerprint for the in-process memo. One entry per
    /// option set: the local report and each peer's options are asked every
    /// replication pass and must not evict each other.
    fn remember_fingerprint(&self, stamp: FingerprintStamp, fingerprint: Digest, high_water: LedgerSeq) {
        let mut memos = self.cognition_fingerprint_memo.lock();
        memos.retain(|memo| !memo.stamp.same_options(&stamp));
        if memos.len() >= FINGERPRINT_MEMO_SLOTS {
            memos.remove(0);
        }
        memos.push(FingerprintMemo { stamp, computed_at: std::time::Instant::now(), fingerprint, high_water });
    }

    fn fingerprint_stamp(&self, options: &CognitionSnapshotOptions) -> Result<FingerprintStamp> {
        // Every commit on `ledger.conn` or another handle is an external commit
        // to the read-only WAL reader and advances its `PRAGMA data_version`,
        // so stamp checks never wait on the shared writer mutex.
        let (data_version, total_changes) = if let Some(mut reader) = self.snapshot_reader()? {
            let conn = reader.as_mut().context("snapshot reader opened")?;
            let data_version: i64 = conn.query_row("PRAGMA data_version", [], |row| row.get(0)).map_err(db)?;
            (data_version, 0)
        } else {
            let conn = self.ledger.conn.lock();
            let data_version: i64 = conn.query_row("PRAGMA data_version", [], |row| row.get(0)).map_err(db)?;
            (data_version, conn.total_changes())
        };
        let mut files = blake3::Hasher::new();
        for root in options.memory_root.iter().chain(&options.workspace_roots) {
            stamp_tree(root, &mut files);
        }
        Ok(FingerprintStamp {
            memory_root: options.memory_root.clone(),
            workspace_roots: options.workspace_roots.clone(),
            include_git_history: options.include_git_history,
            local_boundary_preserved: options.local_boundary_preserved,
            historical_controller_epoch: options.historical_controller_epoch,
            historical_commit_seq: options.historical_commit_seq,
            data_version,
            total_changes,
            files: files.finalize(),
        })
    }

    fn collect_snapshot(
        &self,
        options: &CognitionSnapshotOptions,
        allocate_order: bool,
        archive: bool,
        permit: Option<&shenko_types::installation::InstallationPermit>,
        gate: Option<&crate::roots::ClosureGate<'_>>,
    ) -> Result<Collected> {
        let need_retirements = options.memory_root.is_some() || !options.workspace_roots.is_empty();
        let (rows, derivatives, retired_roots, agent_id, high_water, snapshot_seq) =
            crate::timing::measure("snapshot.rows", || {
                self.snapshot_rows(allocate_order, options.local_boundary_preserved, need_retirements, permit, gate)
            })?;
        let historical_epoch = options.historical_controller_epoch;
        let historical_commit_seq = options.historical_commit_seq;
        let (roots, _declared_roots, _external, missing_external) =
            self.cognition_object_roots_detailed_filtered(&rows, |row| {
                historical_epoch.is_none_or(|epoch| !historical_control_row(
                    row, epoch, historical_commit_seq,
                ))
            });
        let (objects, missing) = crate::timing::measure("snapshot.closure", || self.collect_closure_gated(&roots, gate))?;

        let mut files: Vec<(CognitionFileDescriptor, PathBuf)> = Vec::new();
        let mut file_origins = Vec::new();
        let _validation = crate::timing::Phase::new("snapshot.validate_facts");
        let mut gaps = memory_intent_binding_gaps(&rows);
        gaps.extend(crate::media::media_recovery_gaps(&rows));
        // The REQUIRED-fact closure: a member row whose anchor is missing
        // means this store does not hold a complete set of facts, and the
        // export must say so instead of shipping an archive that claims
        // recoverability.
        gaps.extend(archive_membership_gaps(&rows));
        if let Err(error) = super::root_facts::validate_root_facts(&rows) {
            gaps.push(CognitionGap { kind: "root_required_fact".into(), detail: error.to_string(), blocking: true });
        }
        if let Err(error) = self.validate_obligation_rows(&rows) {
            gaps.push(CognitionGap { kind: "obligation_required_fact".into(), detail: error.to_string(), blocking: true });
        }
        drop(_validation);
        if let Some(root) = &options.memory_root {
            file_origins.push(CognitionFileOrigin::Memory);
            collect_files(
                root,
                CognitionFileOrigin::Memory,
                &retired_roots,
                &mut files,
                &mut gaps,
            )?;
        }
        if !options.workspace_roots.is_empty() {
            file_origins.push(CognitionFileOrigin::Workspace);
            for root in &options.workspace_roots {
                collect_files(
                    root,
                    CognitionFileOrigin::Workspace,
                    &retired_roots,
                    &mut files,
                    &mut gaps,
                )?;
            }
        }
        file_origins.sort_unstable();
        let mut git_history: Option<CognitionGitDescriptor> = None;
        let mut git_bundle: Option<Vec<u8>> = None;
        let mut git_refs: Option<GitRefs> = None;
        if options.include_git_history {
            if let Some(root) = &options.memory_root {
                // Only an archive carries the bundle. The fingerprint covers
                // HEAD and refs alone, so it never packs the whole history.
                let captured = if archive {
                    capture_git_history(root).map(|captured| {
                        if let Some((descriptor, bytes)) = captured {
                            git_refs = Some((descriptor.head.clone(), descriptor.refs.clone()));
                            git_bundle = Some(bytes);
                            git_history = Some(descriptor);
                        }
                    })
                } else {
                    capture_git_refs(root).map(|refs| git_refs = refs)
                };
                match captured {
                    Ok(()) => {}
                    Err(error) => gaps.push(CognitionGap {
                        kind: "git_history".into(),
                        detail: error.to_string(),
                        blocking: true,
                    }),
                }
            }
        }
        for digest in missing {
            gaps.push(CognitionGap {
                kind: "missing_object".into(),
                detail: digest.to_string(),
                blocking: true,
            });
        }
        for digest in missing_external {
            gaps.push(CognitionGap {
                kind: "external_artifact".into(),
                detail: digest.to_string(),
                blocking: false,
            });
        }
        Ok(Collected {
            rows,
            derivatives,
            objects,
            files,
            file_origins,
            git_history,
            git_bundle,
            git_refs,
            gaps,
            agent_id,
            high_water,
            snapshot_seq,
        })
    }

    /// One consistent read snapshot of the replicated facts.
    fn snapshot_rows(
        &self,
        allocate_order: bool,
        local_boundary_preserved: bool,
        need_retirements: bool,
        borrowed: Option<&shenko_types::installation::InstallationPermit>,
        gate: Option<&crate::roots::ClosureGate<'_>>,
    ) -> Result<SnapshotRead> {
        let owned = if allocate_order && borrowed.is_none() {
            crate::timing::measure("snapshot.installation_wait", || self.ledger.acquire_installation(false))?
        } else { None };
        if allocate_order && let Some((domain, _, _)) = &self.ledger.installation {
            borrowed.or(owned.as_ref()).context("snapshot order requires an installation permit")?.validate(domain)?;
        }
        // A read-only snapshot reads every replicated table. In WAL mode a
        // separate reader sees one committed state without holding the
        // shared connection mutex that every step, ingress and UI read waits
        // on. Ordered exports write their sequence, so they stay on it.
        if !allocate_order && let Some(mut reader) = self.snapshot_reader()? {
            let reader = reader.as_mut().context("snapshot reader opened")?;
            let _begin = crate::timing::Phase::new("sqlite.begin_deferred_reader");
            let tx = reader.transaction_with_behavior(TransactionBehavior::Deferred).map_err(db)?;
            drop(_begin);
            if let Some(gate) = gate { gate.check_cancelled()?; }
            let read = self.read_snapshot(&tx, false, local_boundary_preserved, need_retirements, gate)?;
            if let Some(gate) = gate { gate.check_cancelled()?; }
            tx.commit().map_err(db)?;
            return Ok(read);
        }
        let mut conn = crate::timing::measure("sqlite.mutex_wait", || self.ledger.conn.lock());
        let behavior = if allocate_order {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        };
        let _begin = crate::timing::Phase::new(if allocate_order { "sqlite.begin_immediate" } else { "sqlite.begin_deferred" });
        let tx = conn.transaction_with_behavior(behavior).map_err(db)?;
        drop(_begin);
        let _order = gate.filter(|_| allocate_order).and_then(|gate| gate.reserve_order());
        if let Some(gate) = gate { gate.check_cancelled()?; }
        let read = self.read_snapshot(&tx, allocate_order, local_boundary_preserved, need_retirements, gate)?;
        if let Some(gate) = gate { gate.check_cancelled()?; }
        crate::timing::measure("sqlite.commit", || tx.commit()).map_err(db)?;
        Ok(read)
    }

    /// The snapshot reader, or `None` when this database has no file a
    /// second connection could share (an in-memory store).
    pub(crate) fn snapshot_reader(&self) -> Result<Option<parking_lot::MutexGuard<'_, Option<rusqlite::Connection>>>> {
        let path = self.db_path.as_os_str();
        if path.is_empty() || path == ":memory:" || !self.capabilities.wal_mode {
            return Ok(None);
        }
        let mut reader = self.snapshot_reader.lock();
        if reader.is_none() {
            let conn = rusqlite::Connection::open_with_flags(&self.db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
                .context("open the cognition snapshot reader")?;
            conn.busy_timeout(std::time::Duration::from_secs(30)).map_err(db)?;
            crate::contacts::register_profile_slot(&conn).map_err(db)?;
            *reader = Some(conn);
        }
        Ok(Some(reader))
    }

    fn read_snapshot(
        &self,
        tx: &rusqlite::Transaction<'_>,
        allocate_order: bool,
        local_boundary_preserved: bool,
        need_retirements: bool,
        gate: Option<&crate::roots::ClosureGate<'_>>,
    ) -> Result<SnapshotRead> {
        // The subject boundary request is local controller state, not part of
        // this archive schema. A paused head without its request would strand
        // a peer receiver and must never be acknowledged as a complete
        // snapshot. The one exception is the documented same-installation
        // handover: the caller opts in only when the destination installs
        // the complete paused boundary separately before applying.
        let paused: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM subject_branch_heads WHERE mode='paused')",
            [],
            |row| row.get(0),
        ).map_err(db)?;
        ensure!(!paused || local_boundary_preserved, "cognition snapshot unavailable while a local subject boundary is paused; preserve the complete store or resume before exporting");
        let snapshot_seq = if allocate_order {
            let current: Option<i64> = tx
                .query_row(
                    "SELECT sequence FROM cognition_export_order WHERE singleton=1",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db)?;
            let next = current.unwrap_or(0).checked_add(1).ok_or_else(|| {
                anyhow!("cognition export order exhausted its durable integer range")
            })?;
            tx.execute(
                "INSERT INTO cognition_export_order(singleton,sequence) VALUES(1,?1)
                 ON CONFLICT(singleton) DO UPDATE SET sequence=excluded.sequence",
                [next],
            )
            .map_err(db)?;
            Some(u64::try_from(next)?)
        } else {
            None
        };
        let mut rows: Vec<CognitionRow> = Vec::new();
        for spec in TABLES {
            if !local_boundary_preserved && is_local_control_class(spec.name) {
                continue;
            }
            if let Some(gate) = gate { gate.check_cancelled()?; }
            rows.extend(read_table(tx, spec)?);
        }
        let derivatives = read_derivatives(tx)?;
        let retired_roots = if need_retirements {
            let mut stmt = tx.prepare_cached("SELECT path FROM cognition_retirements").map_err(db)?;
            let paths = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(db)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(db)?;
            paths.into_iter().map(PathBuf::from).collect::<BTreeSet<_>>()
        } else {
            BTreeSet::new()
        };
        // Replicated genesis rows stay history; the export is labeled by the
        // subject this installation actually owns, never an arbitrary row.
        let agent_id: Option<EntityId> =
            crate::store::read_local_subject_id(tx, self.ledger.ledger_id())?;
        let high_water: i64 = tx
            .query_row("SELECT COALESCE(MAX(seq),0) FROM commit_log", [], |row| {
                row.get(0)
            })
            .map_err(db)?;
        Ok((
            rows,
            derivatives,
            retired_roots,
            agent_id,
            LedgerSeq(high_water as u64),
            snapshot_seq,
        ))
    }
}

pub(super) fn historical_control_row(
    row: &CognitionRow,
    current_epoch: u64,
    historical_commit_seq: Option<u64>,
) -> bool {
    if !matches!(row.table.as_str(), "inbox_events" | "subject_request_attempts"
        | "control_materializations" | "control_prepared_transitions")
    {
        return false;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(row.value("data").unwrap_or("")) else {
        return false;
    };
    let epoch = value.pointer("/controller_epoch")
        .and_then(serde_json::Value::as_u64)
        .or_else(|| value.pointer("/admission/controller_epoch").and_then(serde_json::Value::as_u64))
        .or_else(|| value.pointer("/payload/admission/controller_epoch").and_then(serde_json::Value::as_u64));
    match (row.table.as_str(), epoch) {
        ("inbox_events", Some(epoch)) => epoch < current_epoch,
        ("subject_request_attempts", _) => historical_commit_seq.is_some_and(|head_seq| {
            value.pointer("/state").and_then(serde_json::Value::as_str) == Some("terminal")
                && value.pointer("/terminal/outcome/status").and_then(serde_json::Value::as_str) == Some("success")
                && value.pointer("/terminal/recorded_commit/seq").and_then(serde_json::Value::as_u64)
                    .is_some_and(|seq| seq < head_seq)
        }),
        ("control_materializations" | "control_prepared_transitions", Some(epoch)) => epoch < current_epoch,
        _ => false,
    }
}

/// Content fingerprint of a snapshot.
///
/// The fingerprint covers the replicated facts, the verified object closure
/// and the memory content. It deliberately does not cover the ledger
/// sequence or the export time: a snapshot that carries the same content is
/// the same snapshot, so recording an acknowledgement can never create new
/// debt and an identity or memory change is visible even when the ledger
/// sequence did not move.
fn fingerprint_of(collected: &Collected) -> Digest {
    fingerprint_parts(
        &collected.rows,
        &collected.objects,
        collected.files.iter().map(|(descriptor, _)| descriptor),
        &collected.file_origins,
        collected.git_refs.as_ref().map(|(head, refs)| (head.as_str(), refs.as_slice())),
    )
}

pub(crate) fn fingerprint_of_manifest(manifest: &CognitionManifest) -> Digest {
    fingerprint_parts(
        &manifest.rows,
        &manifest.objects,
        manifest.files.iter(),
        &manifest.file_origins,
        manifest.git_history.as_ref().map(|descriptor| (descriptor.head.as_str(), descriptor.refs.as_slice())),
    )
}

fn fingerprint_parts<'a>(
    rows: &[CognitionRow],
    objects: &[CognitionObjectDescriptor],
    files: impl IntoIterator<Item = &'a CognitionFileDescriptor>,
    file_origins: &[CognitionFileOrigin],
    git_history: Option<(&str, &[(String, String)])>,
) -> Digest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"shenko-cognition-fingerprint/2\n");
    let mut ordered_rows: Vec<&CognitionRow> = rows.iter().collect();
    ordered_rows.sort_by(|a, b| a.table.cmp(&b.table).then(a.key.cmp(&b.key)));
    for row in ordered_rows {
        hasher.update(b"row\t");
        hasher.update(row.table.as_bytes());
        hasher.update(b"\t");
        hasher.update(row.key.as_bytes());
        for (name, value) in &row.values {
            hasher.update(b"\t");
            hasher.update(name.as_bytes());
            hasher.update(b"=");
            if let Some(value) = value {
                hasher.update(value.as_bytes());
            }
        }
        hasher.update(b"\n");
    }
    // The imported application rows have new storage autoids. Preserve their
    // relative append order using their original durable identities.
    for row in rows.iter().filter(|row| row.table == "cognitive_root_applications") {
        hasher.update(b"root-application-order\t");
        hasher.update(row.key.as_bytes());
        hasher.update(b"\n");
    }
    let mut objects: Vec<&CognitionObjectDescriptor> = objects.iter().collect();
    objects.sort_by(|a, b| a.digest.0.cmp(&b.digest.0));
    for descriptor in objects {
        hasher.update(b"object\t");
        hasher.update(descriptor.digest.0.as_bytes());
        hasher.update(b"\n");
    }
    let mut file_origins = file_origins.to_vec();
    file_origins.sort_unstable();
    for origin in file_origins {
        hasher.update(b"file-origin\t");
        hasher.update(file_origin_name(origin).as_bytes());
        hasher.update(b"\n");
    }
    let mut files: Vec<&CognitionFileDescriptor> = files.into_iter().collect();
    files.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then(file_origin_name(a.origin).cmp(file_origin_name(b.origin)))
            .then(a.digest.0.cmp(&b.digest.0))
    });
    for descriptor in files {
        hasher.update(b"file\t");
        hasher.update(file_origin_name(descriptor.origin).as_bytes());
        hasher.update(b"\t");
        hasher.update(descriptor.path.as_bytes());
        hasher.update(b"\t");
        hasher.update(descriptor.digest.0.as_bytes());
        hasher.update(b"\n");
    }
    if let Some((head, refs)) = git_history {
        hasher.update(b"git-head\t");
        hasher.update(head.as_bytes());
        hasher.update(b"\n");
        let mut refs: Vec<&(String, String)> = refs.iter().collect();
        refs.sort();
        for (name, sha) in refs {
            hasher.update(b"git\t");
            hasher.update(name.as_bytes());
            hasher.update(b"\t");
            hasher.update(sha.as_bytes());
            hasher.update(b"\n");
        }
    }
    Digest(format!("blake3:{}", hasher.finalize().to_hex()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The full cognition fingerprint (stamp, table read and retirements) runs
    /// on the WAL snapshot reader without waiting on `ledger.conn`, and sees
    /// subsequent commits on `ledger.conn` through `PRAGMA data_version`.
    #[test]
    fn fingerprint_reads_without_the_shared_connection() {
        let dir = tempfile::tempdir().unwrap();
        let memory_root = dir.path().join("memory");
        std::fs::create_dir_all(&memory_root).unwrap();
        let store = Arc::new(Store::open(dir.path().join("shenko.db"), dir.path().join("cas")).unwrap());
        let options = CognitionSnapshotOptions {
            memory_root: Some(memory_root),
            ..Default::default()
        };
        let held = store.ledger.conn.lock();
        let (done, finished) = std::sync::mpsc::channel();
        let reader = Arc::clone(&store);
        let worker_options = options.clone();
        let worker = std::thread::spawn(move || {
            let initial = reader.cognition_fingerprint(&worker_options);
            done.send(initial.map(|(fp, _)| fp)).unwrap();
        });
        let first = finished
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("cognition_fingerprint waited on the shared connection")
            .unwrap();
        held.execute(
            "INSERT INTO recovery_sources(source_id,kind,data) VALUES('src-1','peer','{}')",
            [],
        )
        .unwrap();
        drop(held);
        worker.join().unwrap();
        let (second, _) = store.cognition_fingerprint(&options).unwrap();
        assert_ne!(first, second, "WAL reader stamp missed a commit on ledger.conn");
    }
}
