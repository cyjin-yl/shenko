//! Bounded control-prefix and CAS transfer. No RPC repeats the whole history.
use super::{Node, Result, digest};
use crate::{
    ControlEntry,
    control::{collect_admission_references, control_value_digest},
    election::{control_kind_name, state_number},
    objects,
};
use anyhow::{Context as _, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use shenko_types::{
    authority::CommitAdmissionObject,
    native_evidence::{
        AnchoredNativeEvidence, NativeEvidenceObjectIdentity, NATIVE_EVIDENCE_ANCHORED_CODEC_MAJOR,
        NATIVE_EVIDENCE_CLOSURE_BYTES, NATIVE_EVIDENCE_CLOSURE_OBJECTS, NATIVE_EVIDENCE_CODEC,
    },
    object::{Digest, ObjectRef},
};
use std::collections::{BTreeMap, BTreeSet};

pub const CONTROL_CHUNK_BYTES: usize = 64 * 1024;
pub const CONTROL_PAGE_BYTES: usize = 512 * 1024;
pub const MAX_CONTROL_ENTRY_BYTES: usize = 256 * 1024;
const OBJECT_DIGEST_PAGE_SIZE: usize = 2048;
/// One `held_object_digests` statement holds a node.sqlite3 SHARED lock until
/// it finishes. DELETE journal mode blocks the heartbeat renewal commit's
/// EXCLUSIVE lock for that whole statement, so each statement probes only a
/// small chunk: the renewal waits for one bounded chunk and commits before
/// the next chunk starts.
const HELD_DIGEST_CHUNK: usize = 16;

fn held_digest_sql(count: usize) -> String {
    let placeholders = vec!["?"; count].join(",");
    format!("SELECT digest FROM objects WHERE digest IN ({placeholders})")
}

pub(crate) const CONTROL_TRANSPORT_SCHEMA: &str = "
CREATE TABLE node_control_admission_keys(conflict_key TEXT PRIMARY KEY,idx INTEGER NOT NULL);
CREATE UNIQUE INDEX node_control_admission_index ON node_control_admissions(idx);
CREATE TABLE node_control_prefixes(idx INTEGER PRIMARY KEY,digest TEXT NOT NULL,ballot_term INTEGER,proposer TEXT,run_start INTEGER NOT NULL);
CREATE INDEX node_control_kind_index ON node_control_log(kind,idx);
CREATE TABLE node_control_object_closures(digest TEXT NOT NULL REFERENCES objects(digest),media_type TEXT NOT NULL,bytes INTEGER NOT NULL,PRIMARY KEY(digest,media_type));
CREATE TABLE node_control_object_chunks(digest TEXT NOT NULL,total INTEGER NOT NULL,offset INTEGER NOT NULL,bytes BLOB NOT NULL,PRIMARY KEY(digest,offset));";
/// Closure markers in the order their objects arrived. The older table is
/// ordered by digest, so every new marker read and rewrote its own cold page.
pub(crate) const CONTROL_CLOSURE_ORDER_SCHEMA: &str = "
CREATE TABLE node_control_closures(object INTEGER NOT NULL,media_type TEXT NOT NULL,digest TEXT NOT NULL,bytes INTEGER NOT NULL,PRIMARY KEY(object,media_type)) WITHOUT ROWID;";
/// The last object which may have its marker in the older table.
pub(crate) const LAST_OBJECT_MARKED_BY_DIGEST: &str = "last_object_marked_by_digest";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlFrontier {
    pub index: u64,
    pub term: u64,
    pub digest: Digest,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlLogPage {
    pub after: ControlFrontier,
    pub entries: Vec<ControlEntry>,
    pub through: ControlFrontier,
    pub head: ControlFrontier,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlObjectChunk {
    pub digest: Digest,
    pub total: u64,
    pub offset: u64,
    pub bytes: Vec<u8>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlObjectProgress {
    pub complete: bool,
    pub next_offset: u64,
}

#[derive(Default)]
struct NativeEvidenceDeltaBudget {
    seen: BTreeSet<NativeEvidenceObjectIdentity>,
    counted: BTreeSet<Digest>,
    bytes: u64,
}

impl NativeEvidenceDeltaBudget {
    fn include(
        &mut self,
        reference: &ObjectRef,
        predecessors: &BTreeSet<NativeEvidenceObjectIdentity>,
    ) -> Result<bool> {
        let identity = NativeEvidenceObjectIdentity::from(reference);
        if predecessors.contains(&identity) || !self.seen.insert(identity) {
            return Ok(false);
        }
        ensure!(
            self.seen.len() <= NATIVE_EVIDENCE_CLOSURE_OBJECTS,
            "native E1 incremental closure object budget exceeded"
        );
        if self.counted.insert(reference.digest.clone()) {
            self.bytes = self.bytes.checked_add(reference.bytes)
                .filter(|bytes| *bytes <= NATIVE_EVIDENCE_CLOSURE_BYTES)
                .context("native E1 incremental closure byte budget exceeded")?;
        }
        Ok(true)
    }
}

/// Digests seen in the Node CAS and closures seen verified there, both read
/// from committed state. The Node CAS has no delete/update path, so neither
/// fact expires. Consecutive admissions mostly name the same objects; without
/// this each one looks them all up again in an index spread over the disk.
#[derive(Debug, Default)]
pub struct ControlObjectMemory(std::sync::Mutex<SeenObjects>);

#[derive(Debug, Default)]
struct SeenObjects {
    held: std::collections::HashSet<Digest>,
    closures: std::collections::HashMap<(Digest, String), u64>,
}

/// Reaching the limit forgets everything, and one batch keeps at most this
/// many; whatever is not remembered is read again.
const MAX_SEEN_OBJECTS: usize = 65_536;

impl ControlObjectMemory {
    fn seen(&self) -> std::sync::MutexGuard<'_, SeenObjects> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn closure_seen(&self, reference: &ObjectRef) -> Result<bool> {
        let key = (reference.digest.clone(), reference.media_type.clone());
        let Some(bytes) = self.seen().closures.get(&key).copied() else { return Ok(false); };
        ensure!(bytes == reference.bytes, "verified control closure byte length changed");
        Ok(true)
    }

    fn remember_held(&self, digests: impl ExactSizeIterator<Item = Digest>) {
        let mut seen = self.seen();
        if seen.held.len() + digests.len() > MAX_SEEN_OBJECTS { seen.held.clear(); }
        seen.held.extend(digests.take(MAX_SEEN_OBJECTS));
    }

    /// Only for references whose verified closure is already committed.
    pub(crate) fn remember_closures(&self, references: Vec<ObjectRef>) {
        self.remember_held(references.iter().map(|reference| reference.digest.clone()));
        let mut seen = self.seen();
        if seen.closures.len() + references.len() > MAX_SEEN_OBJECTS { seen.closures.clear(); }
        seen.closures.extend(references.into_iter().take(MAX_SEEN_OBJECTS)
            .map(|reference| ((reference.digest, reference.media_type), reference.bytes)));
    }
}

fn is_json_reference(reference: &ObjectRef) -> bool {
    reference.media_type == "application/json" || reference.media_type.ends_with("+json")
}

impl Node {
    /// Share what earlier connections to this same database already saw.
    pub fn share_object_memory(&mut self, seen: std::sync::Arc<ControlObjectMemory>) {
        self.seen = seen;
    }

    pub(crate) fn remember_control_entry(tx: &Transaction<'_>, entry: &ControlEntry) -> Result<()> {
        let previous = if entry.index == 1 {
            Digest::blake3(b"shenko-control-prefix-v2")
        } else {
            Digest(
                tx.query_row(
                    "SELECT digest FROM node_control_prefixes WHERE idx=?1",
                    [i64::try_from(entry.index - 1)?],
                    |row| row.get(0),
                )
                .context("control predecessor digest missing")?,
            )
        };
        let root = digest(&(previous, control_value_digest(entry)?))?;
        let ballot = entry.durability.as_ref().map(|proof| &proof.ballot);
        let mut run_start = entry.index;
        if let Some(ballot) = ballot {
            let prior: Option<(Option<u64>, Option<String>, u64)> = tx
                .query_row(
                    "SELECT ballot_term,proposer,run_start FROM node_control_prefixes WHERE idx=?1",
                    [i64::try_from(entry.index - 1)?],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            if let Some((Some(term), Some(proposer), start)) = prior
                && term == ballot.term
                && proposer == ballot.proposer.to_string()
            {
                run_start = start;
            }
        }
        let old: Option<String> = tx
            .query_row(
                "SELECT digest FROM node_control_prefixes WHERE idx=?1",
                [i64::try_from(entry.index)?],
                |row| row.get(0),
            )
            .optional()?;
        ensure!(
            old.as_ref().is_none_or(|old| *old == root.0),
            "control prefix digest changed at a committed index"
        );
        tx.execute("INSERT OR IGNORE INTO node_control_prefixes(idx,digest,ballot_term,proposer,run_start) VALUES(?1,?2,?3,?4,?5)",
            params![i64::try_from(entry.index)?,root.0,ballot.map(|b| i64::try_from(b.term)).transpose()?,
                ballot.map(|b| b.proposer.to_string()),i64::try_from(run_start)?])?;
        Ok(())
    }

    pub(crate) fn migrate_control_frontiers(tx: &Transaction<'_>, existing: bool) -> Result<()> {
        for entry in Self::control_log_conn(tx)? {
            Self::remember_control_entry(tx, &entry)?;
        }
        tx.execute("INSERT INTO node_control_admission_keys(conflict_key,idx) SELECT conflict_key,idx FROM node_control_admissions",[])?;
        // Inline objects from the development schema-9 format remain in the
        // original immutable entry too. Copying them to CAS changes no value.
        for entry in Self::control_log_conn(tx)?
            .iter()
            .filter(|e| e.kind == crate::ControlKind::Admission)
        {
            let payload: crate::ControlAdmissionPayload =
                serde_json::from_value(entry.payload.clone())?;
            Self::store_admission_objects_tx(tx, &payload.objects)?;
        }
        let accepted: Vec<String> = tx
            .prepare("SELECT data FROM node_control_acceptances")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for raw in accepted {
            let accepted: crate::AcceptedControl = serde_json::from_str(&raw)?;
            if accepted.entry.kind == crate::ControlKind::Admission {
                let payload: crate::ControlAdmissionPayload =
                    serde_json::from_value(accepted.entry.payload)?;
                Self::store_admission_objects_tx(tx, &payload.objects)?;
            }
        }
        // Old full-prefix prepare records remain evidence. A format upgrade
        // cannot reuse one as a compact live promise; the next campaign must
        // recover its accepted value under a strictly later ballot.
        if existing && state_number(tx, "term")? > 0 {
            let term = state_number(tx, "term")?
                .checked_add(1)
                .context("control term exhausted during migration")?;
            crate::election::set_state(tx, "term", &term.to_string())?;
            crate::election::set_state(
                tx,
                "voted_for",
                &Option::<shenko_types::ids::EntityId>::None,
            )?;
            crate::election::set_state(tx, "role", &crate::ElectionRole::Follower)?;
        }
        Ok(())
    }

    pub(crate) fn control_frontier_at(conn: &Connection, index: u64) -> Result<ControlFrontier> {
        if index == 0 {
            return Ok(ControlFrontier {
                index: 0,
                term: 0,
                digest: Digest::blake3(b"shenko-control-prefix-v2"),
            });
        }
        ensure!(
            index <= state_number(conn, "commit_index")?,
            "frontier exceeds the committed control prefix"
        );
        let entry = Self::control_entry(conn, index)?.context("committed control entry missing")?;
        let digest = conn.query_row(
            "SELECT digest FROM node_control_prefixes WHERE idx=?1",
            [i64::try_from(index)?],
            |row| row.get::<_, String>(0),
        )?;
        Ok(ControlFrontier {
            index,
            term: entry.term,
            digest: Digest(digest),
        })
    }

    pub(crate) fn control_frontier_conn(conn: &Connection) -> Result<ControlFrontier> {
        Self::control_frontier_at(conn, state_number(conn, "commit_index")?)
    }
    pub fn control_frontier(&self) -> Result<ControlFrontier> {
        Self::control_frontier_conn(&self.conn)
    }
    pub fn retained_control_frontier(&self, index: u64) -> Result<ControlFrontier> {
        Self::control_frontier_at(&self.conn, index)
    }

    pub(crate) fn last_control_kind(
        conn: &Connection,
        index: u64,
        kind: crate::ControlKind,
    ) -> Result<Option<ControlEntry>> {
        let raw: Option<String> = conn.query_row("SELECT data FROM node_control_log WHERE kind=?1 AND idx<=?2 ORDER BY idx DESC LIMIT 1",
            params![control_kind_name(kind),i64::try_from(index)?],|row|row.get(0)).optional()?;
        raw.map(|raw| Ok(serde_json::from_str(&raw)?)).transpose()
    }

    pub(crate) fn configuration_at_frontier(
        conn: &Connection,
        index: u64,
    ) -> Result<Option<crate::MemberConfiguration>> {
        let Some(entry) =
            Self::last_control_kind(conn, index, crate::ControlKind::MemberConfiguration)?
        else {
            return Ok(None);
        };
        let payload: crate::ConfigurationEntry = serde_json::from_value(entry.payload)?;
        Self::config_at(conn, payload.revision)
    }

    pub(crate) fn prepare_covers_frontier(
        conn: &Connection,
        request: &crate::VoteRequest,
    ) -> Result<bool> {
        Self::prepare_covers_index(conn, request, state_number(conn, "commit_index")?)
    }

    pub(crate) fn prepare_covers_index(
        conn: &Connection,
        request: &crate::VoteRequest,
        index: u64,
    ) -> Result<bool> {
        let current = Self::control_frontier_at(conn, index)?;
        if request.last_log_index > current.index {
            return Ok(false);
        }
        let prepared = Self::control_frontier_at(conn, request.last_log_index)?;
        if prepared.digest != request.prefix_digest || prepared.term != request.last_log_term {
            return Ok(false);
        }
        if current.index == prepared.index {
            return Ok(true);
        }
        let (term, proposer, start): (Option<u64>, Option<String>, u64) = conn.query_row(
            "SELECT ballot_term,proposer,run_start FROM node_control_prefixes WHERE idx=?1",
            [i64::try_from(current.index)?],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        Ok(term == Some(request.term)
            && proposer.as_deref() == Some(request.candidate_id.to_string().as_str())
            && start <= request.last_log_index + 1)
    }

    /// One bounded page, anchored by an exact committed frontier. History is
    /// retained on disk; the wire sends only the missing suffix.
    pub fn control_log_page(&self, after: u64) -> Result<ControlLogPage> {
        let tx = self.conn.unchecked_transaction()?;
        let head = Self::control_frontier_conn(&tx)?;
        ensure!(
            after <= head.index,
            "requested control cursor is ahead of the source"
        );
        let after = Self::control_frontier_at(&tx, after)?;
        let mut through = after.clone();
        let mut entries = Vec::new();
        let mut bytes = 0usize;
        {
            let mut statement = tx.prepare(
                "SELECT data FROM node_control_log WHERE idx>?1 AND idx<=?2 ORDER BY idx",
            )?;
            let rows = statement.query_map(
                params![i64::try_from(after.index)?, i64::try_from(head.index)?],
                |row| row.get::<_, String>(0),
            )?;
            for raw in rows {
                let raw = raw?;
                ensure!(
                    raw.len() <= crate::MAX_NODE_REQUEST / 2,
                    "retained control entry needs a larger explicit recovery transport"
                );
                if !entries.is_empty() && bytes + raw.len() > CONTROL_PAGE_BYTES {
                    break;
                }
                let entry: ControlEntry = serde_json::from_str(&raw)?;
                bytes += raw.len();
                through = Self::control_frontier_at(&tx, entry.index)?;
                entries.push(entry);
            }
        }
        tx.commit()?;
        Ok(ControlLogPage {
            after,
            entries,
            through,
            head,
        })
    }

    pub(crate) fn store_admission_objects_tx(
        tx: &Transaction<'_>,
        objects: &[CommitAdmissionObject],
    ) -> Result<()> {
        for object in objects {
            ensure!(
                object.reference.bytes == u64::try_from(object.bytes.len())?
                    && object.reference.digest == Digest::blake3(&object.bytes),
                "control object digest or length mismatch"
            );
            if let Some(existing) = objects::read(tx, &object.reference.digest)? {
                ensure!(existing == object.bytes, "control CAS digest collision")
            } else {
                objects::insert(tx, &object.reference.digest, &object.bytes)?;
            }
        }
        Ok(())
    }

    pub(crate) fn admission_objects_conn(
        conn: &Connection,
        root: &ObjectRef,
    ) -> Result<Vec<CommitAdmissionObject>> {
        let mut objects = Vec::new();
        Self::visit_admission_objects_conn(conn, root, |object| {
            objects.push(object);
            Ok(())
        })?;
        Ok(objects)
    }

    /// 只取根对象供 Store 判定重放路径，不展开任何子引用。
    pub fn admission_envelope(&self, root: &ObjectRef) -> Result<Vec<u8>> {
        Self::read_admission_object(&self.conn, root)
    }

    fn read_admission_object(conn: &Connection, reference: &ObjectRef) -> Result<Vec<u8>> {
        let bytes = objects::read(conn, &reference.digest)
            .context("invalid control admission object")?
            .with_context(|| format!("control admission object missing: {}", reference.digest))?;
        ensure!(u64::try_from(bytes.len())? == reference.bytes && Digest::blake3(&bytes) == reference.digest,
            "invalid control admission object");
        Ok(bytes)
    }

    pub(crate) fn visit_admission_objects_conn(
        conn: &Connection,
        root: &ObjectRef,
        mut visit: impl FnMut(CommitAdmissionObject) -> Result<()>,
    ) -> Result<()> {
        let mut pending = vec![root.clone()];
        let mut verified = BTreeMap::new();
        let mut expanded = BTreeSet::new();
        while let Some(reference) = pending.pop() {
            let is_json = is_json_reference(&reference);
            let expand = is_json && expanded.insert(reference.digest.clone());
            let previous = verified.insert(reference.digest.clone(), reference.bytes);
            if let Some(length) = previous {
                ensure!(length == reference.bytes, "invalid control admission object length");
                if !expand { continue; }
            }
            let bytes = Self::read_admission_object(conn, &reference)?;
            if expand {
                collect_admission_references(&serde_json::from_slice(&bytes)?, &mut pending);
            }
            // 调用方只保留首次出现的对象。后出现的 JSON 别名仍能展开其子对象。
            if previous.is_none() { visit(CommitAdmissionObject { reference, bytes })?; }
        }
        Ok(())
    }

    /// Which of these named digests the Node CAS already holds. Each stored
    /// object was verified when it was stored and the Node CAS has no
    /// delete/update path, so a sender may leave those bytes out of a later
    /// admission. The probe is one point lookup per digest: an admission
    /// never scans the Node's whole object table to learn this.
    pub fn held_object_digests(
        &self, digests: &[Digest],
    ) -> Result<std::collections::HashSet<Digest>> {
        let (mut held, unseen): (std::collections::HashSet<_>, std::collections::HashSet<_>) = {
            let seen = self.seen.seen();
            digests.iter().cloned().partition(|digest| seen.held.contains(digest))
        };
        // In key order the probes walk the index once. In hash order each one
        // lands on another page, and a disk has to seek for it.
        let mut unseen: Vec<_> = unseen.into_iter().collect();
        unseen.sort_unstable();
        let mut found = Vec::new();
        for page in unseen.chunks(HELD_DIGEST_CHUNK) {
            // Reuse the compiled query, never the cursor or its read lock.
            let mut statement = self.conn.prepare_cached(&held_digest_sql(page.len()))?;
            let names = page.iter().map(|digest| digest.0.as_str());
            let rows = statement.query_map(rusqlite::params_from_iter(names), |row| row.get::<_, String>(0))?;
            for digest in rows { found.push(Digest(digest?)); }
        }
        self.seen.remember_held(found.iter().cloned());
        held.extend(found);
        Ok(held)
    }

    /// Whether the Node CAS holds this object and everything below it. A
    /// sender need not read such a subtree again to order another action.
    pub fn admission_subtree_held(&self, reference: &ObjectRef) -> Result<bool> {
        if self.seen.closure_seen(reference)? { return Ok(true); }
        if self.control_closure_present(reference)? {
            self.seen.remember_closures(vec![reference.clone()]);
            return Ok(true);
        }
        if is_json_reference(reference) { return Ok(false); }
        // Bytes that are not JSON have nothing below them. They need no second
        // copy, but their first admission still has to check the digest.
        let held = objects::length(&self.conn, &reference.digest)? == Some(reference.bytes);
        if held { self.seen.remember_held(std::iter::once(reference.digest.clone())); }
        Ok(held)
    }

    /// Every digest the Node CAS holds. Each was verified when it was
    /// stored, and the Node CAS has no delete/update path, so a sender may
    /// leave these bytes out of a later admission.
    pub fn object_digests(&self) -> Result<std::collections::HashSet<Digest>> {
        let mut digests = std::collections::HashSet::new();
        let mut cursor = String::new();
        loop {
            let mut count = 0;
            {
                // One bounded statement per SHARED lock. Resetting it before
                // the next keyset page lets a waiting heartbeat writer commit
                // even when the CAS is too large to scan inside its grace.
                let mut statement = self.conn.prepare(
                    "SELECT digest FROM objects WHERE digest > ?1 ORDER BY digest LIMIT ?2",
                )?;
                let rows = statement.query_map(params![cursor, OBJECT_DIGEST_PAGE_SIZE], |row| {
                    row.get::<_, String>(0)
                })?;
                for digest in rows {
                    let digest = digest?;
                    digests.insert(Digest(digest.clone()));
                    cursor = digest;
                    count += 1;
                }
            }
            if count < OBJECT_DIGEST_PAGE_SIZE {
                break;
            }
        }
        Ok(digests)
    }

    /// Only a verified, immutable whole subtree can be skipped. Receiving
    /// its root bytes alone never establishes this marker. Node CAS has no
    /// delete/update path; a future collector must preserve these closures.
    pub fn control_closure_present(&self, reference: &ObjectRef) -> Result<bool> {
        Self::control_closure_present_conn(&self.conn, reference)
    }

    fn control_closure_present_conn(conn: &Connection, reference: &ObjectRef) -> Result<bool> {
        let Some(object) = Self::control_object_position(conn, &reference.digest)? else {
            return Ok(false);
        };
        Self::control_marker_at(conn, reference, object)
    }

    fn control_marker_at(conn: &Connection, reference: &ObjectRef, object: i64) -> Result<bool> {
        // The digest keeps a renumbered object from borrowing another marker.
        let mut bytes: Option<u64> = conn
            .query_row(
                "SELECT bytes FROM node_control_closures WHERE object=?1 AND media_type=?2 AND digest=?3",
                params![object, reference.media_type, reference.digest.0],
                |row| row.get(0),
            )
            .optional()?;
        if bytes.is_none() {
            let last: String = conn.query_row(
                "SELECT v FROM meta WHERE k=?1", [LAST_OBJECT_MARKED_BY_DIGEST], |row| row.get(0))
                .context("node storage lacks the position of its last object marked by digest")?;
            if object <= serde_json::from_str::<i64>(&last)? {
                bytes = conn
                    .query_row(
                        "SELECT bytes FROM node_control_object_closures WHERE digest=?1 AND media_type=?2",
                        params![reference.digest.0, reference.media_type],
                        |row| row.get(0),
                    )
                    .optional()?;
            }
        }
        if let Some(bytes) = bytes {
            ensure!(
                bytes == reference.bytes,
                "verified control closure byte length changed"
            );
        }
        Ok(bytes.is_some())
    }

    fn control_object_position(conn: &Connection, digest: &Digest) -> Result<Option<i64>> {
        Ok(conn.query_row("SELECT rowid FROM objects WHERE digest=?1", [&digest.0], |row| row.get(0))
            .optional()?)
    }

    pub(crate) fn verify_admission_closure_tx(
        tx: &Transaction<'_>,
        root: &ObjectRef,
    ) -> Result<()> {
        Self::verify_unseen_closure_tx(tx, root, &ControlObjectMemory::default()).map(drop)
    }

    /// Returns every closure found verified. The caller may remember them
    /// only after this transaction commits.
    pub(crate) fn verify_unseen_closure_tx(
        tx: &Transaction<'_>,
        root: &ObjectRef,
        seen: &ControlObjectMemory,
    ) -> Result<Vec<ObjectRef>> {
        let mut verified = Vec::new();
        // 整次遍历在同一事务中，objects 只追加。把首次查得的行号留到子树验证完毕。
        let mut pending = vec![(root.clone(), None::<i64>)];
        let mut visiting = BTreeSet::new();
        while let Some((reference, finish)) = pending.pop() {
            let key = (reference.digest.clone(), reference.media_type.clone());
            if let Some(object) = finish {
                tx.execute("INSERT OR REPLACE INTO node_control_closures(object,media_type,digest,bytes) VALUES(?1,?2,?3,?4)",
                    params![object,reference.media_type,reference.digest.0,i64::try_from(reference.bytes)?])?;
                visiting.remove(&key);
                verified.push(reference);
                continue;
            }
            if seen.closure_seen(&reference)? {
                continue;
            }
            let object = Self::control_object_position(tx, &reference.digest)?
                .with_context(|| format!("control admission object missing: {}", reference.digest))?;
            if Self::control_marker_at(tx, &reference, object)? {
                verified.push(reference);
                continue;
            }
            ensure!(
                visiting.insert(key),
                "control content graph contains a cycle"
            );
            let bytes = objects::read_at(tx, object)
                .context("invalid control admission object")?
                .with_context(|| format!("control admission object missing: {}", reference.digest))?;
            ensure!(
                reference.bytes == bytes.len() as u64 && reference.digest == Digest::blake3(&bytes),
                "invalid control admission object"
            );
            let mut children = Vec::new();
            if is_json_reference(&reference) {
                collect_admission_references(&serde_json::from_slice(&bytes)?, &mut children);
            }
            pending.push((reference, Some(object)));
            pending.extend(children.into_iter().map(|reference| (reference, None)));
        }
        Ok(verified)
    }

    pub fn control_object_progress(
        &self,
        digest: &Digest,
        total: u64,
    ) -> Result<ControlObjectProgress> {
        if let Some(size) = objects::length(&self.conn, digest)? {
            ensure!(size == total, "control object size conflicts");
            return Ok(ControlObjectProgress {
                complete: true,
                next_offset: total,
            });
        }
        let last: Option<(u64,u64,u64)> = self.conn.query_row(
            "SELECT offset,length(bytes),total FROM node_control_object_chunks WHERE digest=?1 ORDER BY offset DESC LIMIT 1",
            [&digest.0],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).optional()?;
        let next_offset = if let Some((offset, length, stored_total)) = last {
            ensure!(
                stored_total == total,
                "control object transfer size changed"
            );
            offset + length
        } else {
            0
        };
        Ok(ControlObjectProgress {
            complete: false,
            next_offset,
        })
    }

    pub fn store_control_object_chunk(
        &mut self,
        chunk: &ControlObjectChunk,
    ) -> Result<ControlObjectProgress> {
        ensure!(
            chunk.digest.canonical_blake3_hex().is_some()
                && chunk.bytes.len() <= CONTROL_CHUNK_BYTES,
            "invalid control object chunk identity or frame size"
        );
        let end = chunk
            .offset
            .checked_add(u64::try_from(chunk.bytes.len())?)
            .context("control object offset overflow")?;
        ensure!(
            end <= chunk.total
                && chunk.offset.is_multiple_of(CONTROL_CHUNK_BYTES as u64)
                && (end == chunk.total || chunk.bytes.len() == CONTROL_CHUNK_BYTES),
            "control object chunk boundary mismatch"
        );
        i64::try_from(chunk.total).context("control object exceeds SQLite size range")?;
        let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
        if let Some(size) = objects::length(&tx, &chunk.digest)? {
            ensure!(size == chunk.total, "control object size conflicts");
            tx.commit()?;
            return Ok(ControlObjectProgress {
                complete: true,
                next_offset: size,
            });
        }
        let previous: Option<(u64, Vec<u8>)> = tx
            .query_row(
                "SELECT total,bytes FROM node_control_object_chunks WHERE digest=?1 AND offset=?2",
                params![chunk.digest.0, i64::try_from(chunk.offset)?],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let last: Option<(u64,u64,u64)> = tx.query_row(
            "SELECT offset,length(bytes),total FROM node_control_object_chunks WHERE digest=?1 ORDER BY offset DESC LIMIT 1",
            [&chunk.digest.0],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).optional()?;
        let next = if let Some((offset, length, total)) = last {
            ensure!(total == chunk.total, "control object transfer size changed");
            offset + length
        } else {
            0
        };
        let next = if let Some((total, bytes)) = previous {
            ensure!(
                total == chunk.total && bytes == chunk.bytes,
                "control object chunk changed on retry"
            );
            next
        } else {
            ensure!(
                chunk.offset == next,
                "control object transfer must continue its durable cursor"
            );
            tx.execute("INSERT INTO node_control_object_chunks(digest,total,offset,bytes) VALUES(?1,?2,?3,?4)",
                params![chunk.digest.0,i64::try_from(chunk.total)?,i64::try_from(chunk.offset)?,chunk.bytes])?;
            end
        };
        let finished = next == chunk.total;
        if finished {
            // Assemble and hash once, after all contiguous chunks are durable.
            // Earlier chunks are not reread for every append.
            let mut complete = Vec::with_capacity(usize::try_from(chunk.total)?);
            {
                let mut statement = tx.prepare(
                    "SELECT bytes FROM node_control_object_chunks WHERE digest=?1 ORDER BY offset",
                )?;
                let rows =
                    statement.query_map([&chunk.digest.0], |row| row.get::<_, Vec<u8>>(0))?;
                for bytes in rows {
                    complete.extend(bytes?);
                }
            }
            ensure!(
                Digest::blake3(&complete) == chunk.digest,
                "completed control object digest mismatch"
            );
            objects::insert(&tx, &chunk.digest, &complete)?;
            tx.execute(
                "DELETE FROM node_control_object_chunks WHERE digest=?1",
                [&chunk.digest.0],
            )?;
        }
        tx.commit()?;
        Ok(ControlObjectProgress {
            complete: finished,
            next_offset: next,
        })
    }

    /// Read direct typed references after a bounded transfer completed. The
    /// caller walks this closure locally; no unbounded reference list is sent.
    pub fn control_object_children(&self, reference: &ObjectRef) -> Result<Vec<ObjectRef>> {
        let bytes = objects::read(&self.conn, &reference.digest)?.context("control object missing")?;
        ensure!(
            reference.bytes == bytes.len() as u64 && reference.digest == Digest::blake3(&bytes),
            "control object reference mismatch"
        );
        let mut references = Vec::new();
        if reference.media_type == "application/json" || reference.media_type.ends_with("+json") {
            collect_admission_references(&serde_json::from_slice(&bytes)?, &mut references);
        }
        Ok(references)
    }

    pub fn read_control_object_chunk(
        &self,
        digest: &Digest,
        offset: u64,
    ) -> Result<ControlObjectChunk> {
        let total = objects::length(&self.conn, digest)?.context("control object missing")?;
        ensure!(offset <= total, "control object cursor is past the content");
        let bytes = objects::read_range(&self.conn, digest, usize::try_from(offset)?, CONTROL_CHUNK_BYTES)?
            .context("control object missing")?;
        Ok(ControlObjectChunk {
            digest: digest.clone(),
            total,
            offset,
            bytes,
        })
    }
}

impl Node {
    /// Bring two replicas to their common certified frontier using bounded
    /// pages. The caller supplies one already authenticated peer route. This
    /// mechanism performs factual replication only; votes and acceptances are
    /// separate requests and never inferred from a successful page transfer.
    pub fn synchronize_control_peer(
        &mut self,
        peer: shenko_types::ids::EntityId,
        exchange: &mut impl FnMut(crate::Request) -> Result<serde_json::Value>,
    ) -> Result<ControlFrontier> {
        let mut remote: ControlFrontier =
            serde_json::from_value(exchange(crate::Request::ControlFrontier)?)?;
        let local = self.control_frontier()?;
        if remote.index > local.index {
            let target = remote.index;
            let mut cursor = local;
            while cursor.index < target {
                let page: ControlLogPage =
                    serde_json::from_value(exchange(crate::Request::ControlPage {
                        after_index: cursor.index,
                    })?)?;
                ensure!(
                    page.after == cursor && !page.entries.is_empty(),
                    "peer control page does not extend the retained frontier"
                );
                for entry in &page.entries {
                    self.pull_entry_objects(entry, exchange)?;
                }
                let outcome = self.append_control_entries(&crate::AppendRequest {
                    schema: crate::ELECTION_WIRE_SCHEMA,
                    leader_id: peer,
                    prev_index: cursor.index,
                    prev_term: cursor.term,
                    entries: page.entries,
                    proposal: None,
                })?;
                ensure!(
                    outcome.reason == "accepted",
                    "peer control suffix refused: {}",
                    outcome.reason
                );
                cursor = self.control_frontier()?;
                ensure!(
                    cursor == page.through,
                    "peer page frontier differs from its verified values"
                );
            }
            remote = cursor;
        } else {
            ensure!(
                self.retained_control_frontier(remote.index)? == remote,
                "peer committed control prefix diverges; no history may be overwritten"
            );
            let own = self.local_node_id()?.context("node not initialized")?;
            while remote.index < local.index {
                let page = self.control_log_page(remote.index)?;
                ensure!(
                    page.after == remote && !page.entries.is_empty(),
                    "local control suffix changed during transfer"
                );
                for entry in &page.entries {
                    self.push_entry_objects(entry, exchange)?;
                }
                let outcome: crate::AppendOutcome =
                    serde_json::from_value(exchange(crate::Request::Append {
                        request: crate::AppendRequest {
                            schema: crate::ELECTION_WIRE_SCHEMA,
                            leader_id: own,
                            prev_index: remote.index,
                            prev_term: remote.term,
                            entries: page.entries,
                            proposal: None,
                        },
                    })?)?;
                ensure!(
                    outcome.reason == "accepted",
                    "control catch-up refused: {}",
                    outcome.reason
                );
                remote = serde_json::from_value(exchange(crate::Request::ControlFrontier)?)?;
                ensure!(
                    remote.index >= page.through.index
                        && remote.index <= self.control_frontier()?.index
                        && self.retained_control_frontier(remote.index)? == remote,
                    "receiver did not retain the transferred control frontier"
                );
            }
        }
        Ok(remote)
    }

    fn pull_entry_objects(
        &mut self,
        entry: &ControlEntry,
        exchange: &mut impl FnMut(crate::Request) -> Result<serde_json::Value>,
    ) -> Result<()> {
        if entry.kind == crate::ControlKind::Admission {
            let payload: crate::ControlAdmissionPayload =
                serde_json::from_value(entry.payload.clone())?;
            if !payload.objects.is_empty() {
                let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
                Self::store_admission_objects_tx(&tx, &payload.objects)?;
                tx.commit()?;
            }
            self.pull_control_objects(&payload.admission.payload_ref, exchange)?;
        }
        Ok(())
    }

    fn push_entry_objects(
        &self,
        entry: &ControlEntry,
        exchange: &mut impl FnMut(crate::Request) -> Result<serde_json::Value>,
    ) -> Result<()> {
        if entry.kind == crate::ControlKind::Admission {
            let payload: crate::ControlAdmissionPayload =
                serde_json::from_value(entry.payload.clone())?;
            self.push_control_objects(&payload.admission.payload_ref, exchange)?;
        }
        Ok(())
    }

    fn push_control_objects(
        &self,
        root: &ObjectRef,
        exchange: &mut impl FnMut(crate::Request) -> Result<serde_json::Value>,
    ) -> Result<()> {
        let mut pending = vec![root.clone()];
        let mut seen = BTreeSet::new();
        while let Some(reference) = pending.pop() {
            if !seen.insert((reference.digest.clone(), reference.media_type.clone())) {
                continue;
            }
            let closed: bool =
                serde_json::from_value(exchange(crate::Request::ControlClosurePresent {
                    reference: reference.clone(),
                })?)?;
            if closed {
                continue;
            }
            let mut progress: ControlObjectProgress =
                serde_json::from_value(exchange(crate::Request::ControlObjectProgress {
                    digest: reference.digest.clone(),
                    total: reference.bytes,
                })?)?;
            while !progress.complete {
                let chunk =
                    self.read_control_object_chunk(&reference.digest, progress.next_offset)?;
                ensure!(
                    chunk.total == reference.bytes,
                    "retained control object reference differs from its bytes"
                );
                let end = chunk.offset + chunk.bytes.len() as u64;
                progress = serde_json::from_value(exchange(crate::Request::StoreControlObject {
                    chunk,
                })?)?;
                ensure!(
                    progress.next_offset >= end && progress.next_offset <= reference.bytes,
                    "receiver returned an invalid control object cursor"
                );
            }
            ensure!(
                progress.next_offset == reference.bytes,
                "receiver completed another object size"
            );
            pending.extend(self.control_object_children(&reference)?);
        }
        Ok(())
    }

    fn pull_control_objects(
        &mut self,
        root: &ObjectRef,
        exchange: &mut impl FnMut(crate::Request) -> Result<serde_json::Value>,
    ) -> Result<()> {
        self.pull_objects_bounded(root, exchange, usize::MAX, u64::MAX)
    }

    /// Reuse immutable CAS transport without adding an admission, vote, log
    /// entry, execution receipt or grant. The Store adapter selects the root
    /// from its actual source observations before calling this method.
    pub fn retain_native_evidence_objects(
        &mut self,
        root: &ObjectRef,
        objects: &[CommitAdmissionObject],
        local_predecessor: &mut impl FnMut(&ObjectRef, bool) -> Result<Vec<CommitAdmissionObject>>,
    ) -> Result<()> {
        ensure!(objects.len() <= NATIVE_EVIDENCE_CLOSURE_OBJECTS, "native E1 closure object budget exceeded");
        let bytes = objects.iter().try_fold(0u64, |total, object| total.checked_add(object.reference.bytes));
        ensure!(bytes.is_some_and(|bytes| bytes <= NATIVE_EVIDENCE_CLOSURE_BYTES), "native E1 closure byte budget exceeded");
        let envelope = if Self::is_anchored_native_evidence(root) {
            let root_object = objects.iter().find(|object| {
                NativeEvidenceObjectIdentity::from(&object.reference)
                    == NativeEvidenceObjectIdentity::from(root)
            }).context("anchored native E1 envelope is missing from its objects")?;
            Some(AnchoredNativeEvidence::decode(root, &root_object.bytes)
                .map_err(anyhow::Error::msg)?)
        } else {
            None
        };
        if let Some(envelope) = &envelope {
            self.cache_local_native_evidence_predecessors(envelope, local_predecessor)?;
        }
        let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
        // Inspect the immutable predecessor graph BEFORE accepting any of the
        // supplied bytes. E1 transport cannot repair or introduce a missing T1.
        let predecessors = envelope.as_ref()
            .map(|envelope| Self::native_evidence_predecessors_conn(&tx, envelope))
            .transpose()?;
        Self::store_admission_objects_tx(&tx, objects)?;
        if let Some(predecessors) = &predecessors {
            let (_, budget) = Self::native_evidence_delta_objects_conn(&tx, root, predecessors)?;
            ensure!(objects.iter().all(|object| {
                budget.seen.contains(&NativeEvidenceObjectIdentity::from(&object.reference))
            }), "native E1 transport includes objects outside its incremental closure");
        }
        Self::verify_admission_closure_tx(&tx, root)?;
        tx.commit()?;
        Ok(())
    }

    pub fn pull_native_evidence_objects(
        &mut self,
        root: &ObjectRef,
        exchange: &mut impl FnMut(crate::Request) -> Result<serde_json::Value>,
        local_predecessor: &mut impl FnMut(&ObjectRef, bool) -> Result<Vec<CommitAdmissionObject>>,
    ) -> Result<Vec<CommitAdmissionObject>> {
        if !Self::is_anchored_native_evidence(root) {
            // The capacity and interpretation of original codecs stay fixed.
            self.pull_objects_bounded(root, exchange, NATIVE_EVIDENCE_CLOSURE_OBJECTS, NATIVE_EVIDENCE_CLOSURE_BYTES)?;
            return self.admission_objects(root);
        }
        ensure!(root.bytes <= NATIVE_EVIDENCE_CLOSURE_BYTES, "native E1 envelope byte budget exceeded");
        self.pull_native_evidence_object(root, exchange)?;
        let envelope = AnchoredNativeEvidence::decode(root, &Self::native_evidence_object_conn(&self.conn, root)?.bytes)
            .map_err(anyhow::Error::msg)?;
        self.cache_local_native_evidence_predecessors(&envelope, local_predecessor)?;
        let predecessors = Self::native_evidence_predecessors_conn(&self.conn, &envelope)?;
        let mut budget = NativeEvidenceDeltaBudget::default();
        let mut pending = vec![root.clone()];
        let mut objects = BTreeMap::new();
        while let Some(reference) = pending.pop() {
            if !budget.include(&reference, &predecessors)? {
                continue;
            }
            self.pull_native_evidence_object(&reference, exchange)?;
            let object = Self::native_evidence_object_conn(&self.conn, &reference)?;
            Self::native_evidence_children(&object, &mut pending)?;
            objects.entry(reference.digest).or_insert(object);
        }
        let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
        Self::verify_admission_closure_tx(&tx, root)?;
        tx.commit()?;
        Ok(objects.into_values().collect())
    }

    fn is_anchored_native_evidence(root: &ObjectRef) -> bool {
        root.codec.name == NATIVE_EVIDENCE_CODEC
            && root.codec.major == NATIVE_EVIDENCE_ANCHORED_CODEC_MAJOR
    }

    /// Populate only this Node's byte cache from already applied, verified
    /// LOCAL Store predecessors. The adapter must use Store's factual
    /// predecessor lookup, never the remote E1 exchange. This grants no
    /// admission and installs no Store history. Existing closure markers are
    /// not repaired here: their actual bytes are checked by the inventory walk.
    /// The callback always validates actual local application; its bool asks
    /// for bytes only when this Node does not already have a closed cache.
    fn cache_local_native_evidence_predecessors(
        &mut self,
        envelope: &AnchoredNativeEvidence,
        local_predecessor: &mut impl FnMut(&ObjectRef, bool) -> Result<Vec<CommitAdmissionObject>>,
    ) -> Result<()> {
        for root in &envelope.predecessor_roots {
            let cached = self.control_closure_present(root)?;
            let objects = local_predecessor(root, !cached)
                .context("native E1 requires its original predecessor already applied locally")?;
            if cached {
                continue;
            }
            let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
            Self::store_admission_objects_tx(&tx, &objects)?;
            Self::verify_admission_closure_tx(&tx, root)?;
            tx.commit()?;
        }
        Ok(())
    }

    fn native_evidence_object_conn(conn: &Connection, reference: &ObjectRef) -> Result<CommitAdmissionObject> {
        let bytes = objects::read(conn, &reference.digest)?
            .with_context(|| format!("native E1 predecessor or observation object missing: {}", reference.digest))?;
        ensure!(reference.bytes == bytes.len() as u64 && reference.digest == Digest::blake3(&bytes),
            "native E1 predecessor or observation object differs from its reference");
        Ok(CommitAdmissionObject { reference: reference.clone(), bytes })
    }

    fn native_evidence_children(object: &CommitAdmissionObject, pending: &mut Vec<ObjectRef>) -> Result<()> {
        if object.reference.media_type == "application/json" || object.reference.media_type.ends_with("+json") {
            collect_admission_references(&serde_json::from_slice(&object.bytes)?, pending);
        }
        Ok(())
    }

    fn native_evidence_predecessors_conn(
        conn: &Connection,
        envelope: &AnchoredNativeEvidence,
    ) -> Result<BTreeSet<NativeEvidenceObjectIdentity>> {
        for root in &envelope.predecessor_roots {
            ensure!(Self::control_closure_present_conn(conn, root)?,
                "native E1 predecessor closure was not already verified locally");
        }
        let mut pending = envelope.predecessor_roots.clone();
        let mut inventory = BTreeSet::new();
        while let Some(reference) = pending.pop() {
            if !inventory.insert(NativeEvidenceObjectIdentity::from(&reference)) {
                continue;
            }
            // Recheck actual bytes, including opaque bulk leaves. A closure
            // marker alone must not conceal corruption or a missing object.
            let object = Self::native_evidence_object_conn(conn, &reference)?;
            Self::native_evidence_children(&object, &mut pending)?;
        }
        Ok(inventory)
    }

    fn native_evidence_delta_objects_conn(
        conn: &Connection,
        root: &ObjectRef,
        predecessors: &BTreeSet<NativeEvidenceObjectIdentity>,
    ) -> Result<(Vec<CommitAdmissionObject>, NativeEvidenceDeltaBudget)> {
        let mut pending = vec![root.clone()];
        let mut budget = NativeEvidenceDeltaBudget::default();
        let mut objects = BTreeMap::new();
        while let Some(reference) = pending.pop() {
            if !budget.include(&reference, predecessors)? {
                continue;
            }
            let object = Self::native_evidence_object_conn(conn, &reference)?;
            Self::native_evidence_children(&object, &mut pending)?;
            objects.entry(reference.digest).or_insert(object);
        }
        Ok((objects.into_values().collect(), budget))
    }

    fn pull_native_evidence_object(
        &mut self,
        reference: &ObjectRef,
        exchange: &mut impl FnMut(crate::Request) -> Result<serde_json::Value>,
    ) -> Result<()> {
        let mut progress = self.control_object_progress(&reference.digest, reference.bytes)?;
        while !progress.complete {
            let chunk: ControlObjectChunk = serde_json::from_value(exchange(crate::Request::ReadControlObject {
                digest: reference.digest.clone(),
                offset: progress.next_offset,
            })?)?;
            ensure!(chunk.digest == reference.digest && chunk.total == reference.bytes
                && chunk.offset == progress.next_offset,
                "peer native E1 object chunk differs from the requested reference and cursor");
            progress = self.store_control_object_chunk(&chunk)?;
        }
        Ok(())
    }

    fn pull_objects_bounded(
        &mut self,
        root: &ObjectRef,
        exchange: &mut impl FnMut(crate::Request) -> Result<serde_json::Value>,
        max_objects: usize,
        max_bytes: u64,
    ) -> Result<()> {
        let mut pending = vec![root.clone()];
        let mut seen = BTreeSet::new();
        let mut counted = BTreeSet::new();
        let mut total = 0u64;
        while let Some(reference) = pending.pop() {
            ensure!(pending.len() < max_objects, "factual CAS reference budget exceeded");
            if !seen.insert((reference.digest.clone(), reference.media_type.clone())) {
                continue;
            }
            if counted.insert(reference.digest.clone()) {
                ensure!(counted.len() <= max_objects, "factual CAS object budget exceeded");
                total = total.checked_add(reference.bytes).filter(|bytes| *bytes <= max_bytes)
                    .context("factual CAS byte budget exceeded")?;
            }
            if max_objects == usize::MAX && self.control_closure_present(&reference)? {
                continue;
            }
            let mut progress = self.control_object_progress(&reference.digest, reference.bytes)?;
            while !progress.complete {
                let chunk: ControlObjectChunk =
                    serde_json::from_value(exchange(crate::Request::ReadControlObject {
                        digest: reference.digest.clone(),
                        offset: progress.next_offset,
                    })?)?;
                ensure!(
                    chunk.digest == reference.digest
                        && chunk.total == reference.bytes
                        && chunk.offset == progress.next_offset,
                    "peer control object chunk differs from the requested reference and cursor"
                );
                progress = self.store_control_object_chunk(&chunk)?;
            }
            pending.extend(self.control_object_children(&reference)?);
        }
        let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
        Self::verify_admission_closure_tx(&tx, root)?;
        tx.commit()?;
        Ok(())
    }

    /// A compact prepare response may reveal a newer committed prefix or an
    /// accepted original plan. Obtain those immutable bytes before tallying;
    /// the prepare/accept validation still decides whether it grants authority.
    pub fn learn_control_prepare(
        &mut self,
        response: &crate::VoteResponse,
        exchange: &mut impl FnMut(crate::Request) -> Result<serde_json::Value>,
    ) -> Result<()> {
        if response.committed.index > self.control_frontier()?.index {
            self.synchronize_control_peer(response.responder_id, exchange)?;
        }
        if let Some(accepted) = &response.accepted_control {
            self.pull_entry_objects(&accepted.entry, exchange)?;
        }
        Ok(())
    }

    /// Obtain an actual durable acceptance after bounded prefix/content
    /// transfer. The caller chooses whether to deliver this reply to its
    /// learner; a lost reply leaves the remote acceptance recoverable.
    pub fn replicate_control_to(
        &mut self,
        peer: shenko_types::ids::EntityId,
        request: &crate::ControlReplication,
        exchange: &mut impl FnMut(crate::Request) -> Result<serde_json::Value>,
    ) -> Result<crate::ControlAcknowledgement> {
        self.synchronize_control_peer(peer, exchange)?;
        self.push_entry_objects(&request.accepted.entry, exchange)?;
        let ack: crate::ControlAcknowledgement =
            serde_json::from_value(exchange(crate::Request::AcceptControl {
                request: request.clone(),
            })?)?;
        ensure!(
            ack.responder_id == peer,
            "control acknowledgement does not name the authenticated peer route"
        );
        Ok(ack)
    }
}

#[cfg(test)]
mod admission_object_tests {
    use super::*;

    #[test]
    fn object_digests_releases_node_lock_between_keyset_pages() {
        use std::sync::{Arc, Mutex};

        let directory = tempfile::tempdir().unwrap();
        use std::os::unix::fs::DirBuilderExt;
        let node_directory = directory.path().join("node");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&node_directory)
            .unwrap();
        let mut node = Node::open(&node_directory).unwrap();
        node.conn
            .execute(
                "INSERT INTO meta(k,v) VALUES('heartbeat-probe','initial')",
                [],
            )
            .unwrap();
        let mut expected = std::collections::HashSet::new();
        {
            let tx = node.conn.transaction().unwrap();
            for index in 0..OBJECT_DIGEST_PAGE_SIZE * 2 + 1 {
                let digest = Digest::blake3(format!("object-{index}").as_bytes());
                tx.execute(
                    "INSERT INTO objects(digest,bytes) VALUES(?1,?2)",
                    params![digest.0, &b""[..]],
                )
                .unwrap();
                expected.insert(digest);
            }
            tx.commit().unwrap();
        }

        let writer = Arc::new(Mutex::new(Some(
            rusqlite::Connection::open(node_directory.join("node.sqlite3")).unwrap(),
        )));
        writer
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .busy_timeout(std::time::Duration::from_millis(10))
            .unwrap();
        let callback_writer = Arc::clone(&writer);
        let selects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let callback_selects = Arc::clone(&selects);
        let stepped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let callback_stepped = Arc::clone(&stepped);
        node.conn
            .progress_handler(1024, Some(move || {
                callback_stepped.store(true, std::sync::atomic::Ordering::Relaxed);
                false
            }));
        let commits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let callback_commits = Arc::clone(&commits);
        let authorizer_stepped = Arc::clone(&stepped);
        node.conn.authorizer(Some(move |context: rusqlite::hooks::AuthContext<'_>| {
            match context.action {
                rusqlite::hooks::AuthAction::Select => {
                    callback_selects.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                rusqlite::hooks::AuthAction::Read {
                    table_name: "objects",
                    column_name: "digest",
                } if callback_selects.load(std::sync::atomic::Ordering::Relaxed) == 2
                    && callback_commits.load(std::sync::atomic::Ordering::Relaxed) == 0 =>
                {
                    // SQLITE_SELECT counts prepared statements, while
                    // SQLITE_READ can fire more than once per statement.
                    // The second SELECT is prepared only after the first
                    // page statement was reset and its SHARED lock dropped.
                    assert!(
                        authorizer_stepped.load(std::sync::atomic::Ordering::Relaxed),
                        "the writer ran before the first page was scanned"
                    );
                    let writer = callback_writer.lock().unwrap().take().unwrap();
                    writer
                        .execute_batch(
                            "BEGIN IMMEDIATE;
                             UPDATE meta SET v='committed' WHERE k='heartbeat-probe';
                             COMMIT;",
                        )
                        .unwrap();
                    callback_commits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                _ => {}
            }
            rusqlite::hooks::Authorization::Allow
        }));

        let actual = node.object_digests().unwrap();
        assert!(
            selects.load(std::sync::atomic::Ordering::Relaxed) >= 2,
            "the inventory never exposed a between-page lock boundary"
        );
        assert_eq!(commits.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(actual, expected);
        let committed: String = node
            .conn
            .query_row(
                "SELECT v FROM meta WHERE k='heartbeat-probe'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(committed, "committed");
    }

    /// The authority probe (`held_object_digests`) must not hold a node.sqlite3
    /// SHARED lock across the whole probe: in DELETE journal mode that blocks
    /// the heartbeat renewal commit. Each chunk is its own short statement, so
    /// a waiting writer can commit between chunks, and a read larger than one
    /// chunk never runs as one long SHARED lock.
    #[test]
    fn held_object_digests_releases_node_lock_between_chunks() {
        use std::sync::{Arc, Mutex};

        let directory = tempfile::tempdir().unwrap();
        use std::os::unix::fs::DirBuilderExt;
        let node_directory = directory.path().join("node");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&node_directory)
            .unwrap();
        let mut node = Node::open(&node_directory).unwrap();
        node.conn
            .execute(
                "INSERT INTO meta(k,v) VALUES('heartbeat-probe','initial')",
                [],
            )
            .unwrap();
        let mut digests = Vec::new();
        {
            let tx = node.conn.transaction().unwrap();
            for index in 0..HELD_DIGEST_CHUNK * 3 + 4 {
                let digest = Digest::blake3(format!("held-object-{index}").as_bytes());
                tx.execute(
                    "INSERT INTO objects(digest,bytes) VALUES(?1,?2)",
                    params![digest.0, &b""[..]],
                )
                .unwrap();
                digests.push(digest);
            }
            tx.commit().unwrap();
        }
        let expected: std::collections::HashSet<_> = digests.iter().cloned().collect();

        let writer = Arc::new(Mutex::new(Some(
            rusqlite::Connection::open(node_directory.join("node.sqlite3")).unwrap(),
        )));
        writer
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .busy_timeout(std::time::Duration::from_millis(10))
            .unwrap();
        let callback_writer = Arc::clone(&writer);
        let selects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let callback_selects = Arc::clone(&selects);
        let commits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let callback_commits = Arc::clone(&commits);
        node.conn.authorizer(Some(move |context: rusqlite::hooks::AuthContext<'_>| {
            match context.action {
                rusqlite::hooks::AuthAction::Select => {
                    callback_selects.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                rusqlite::hooks::AuthAction::Read {
                    table_name: "objects",
                    column_name: "digest",
                } if callback_selects.load(std::sync::atomic::Ordering::Relaxed) == 2
                    && callback_commits.load(std::sync::atomic::Ordering::Relaxed) == 0 =>
                {
                    // The short tail is prepared after all full chunks have
                    // returned their statement to the cache.
                    let writer = callback_writer.lock().unwrap().take().unwrap();
                    writer
                        .execute_batch(
                            "BEGIN IMMEDIATE;
                             UPDATE meta SET v='committed' WHERE k='heartbeat-probe';
                             COMMIT;",
                        )
                        .unwrap();
                    callback_commits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                _ => {}
            }
            rusqlite::hooks::Authorization::Allow
        }));

        let actual = node.held_object_digests(&digests).unwrap();
        assert_eq!(actual, expected);
        // SQLite authorizes on prepare. Three full pages share one compiled
        // query and the four remaining digests use a second query.
        assert_eq!(selects.load(std::sync::atomic::Ordering::Relaxed), 2);
        for (size, runs) in [(HELD_DIGEST_CHUNK, 3), (4, 1)] {
            let stmt = node.conn.prepare_cached(&held_digest_sql(size)).unwrap();
            assert_eq!(stmt.get_status(rusqlite::StatementStatus::Run), runs);
        }
        assert_eq!(commits.load(std::sync::atomic::Ordering::Relaxed), 1);
        let committed: String = node
            .conn
            .query_row(
                "SELECT v FROM meta WHERE k='heartbeat-probe'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(committed, "committed");
    }

    fn object_reference(connection: &Connection, bytes: &[u8], media_type: &str) -> ObjectRef {
        let digest = Digest::blake3(bytes);
        connection
            .execute(
                "INSERT OR IGNORE INTO objects(digest,bytes) VALUES(?1,?2)",
                params![digest.0, bytes],
            )
            .unwrap();
        ObjectRef {
            digest,
            bytes: u64::try_from(bytes.len()).unwrap(),
            media_type: media_type.to_owned(),
            store_namespace: "control".to_owned(),
            locator: String::new(),
            codec: shenko_types::object::SchemaRef {
                name: "test".to_owned(),
                major: 1,
                digest: Digest::blake3(b"test"),
            },
        }
    }

    #[test]
    fn seen_objects_are_not_looked_up_again() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().join("node");
        let mut node = Node::open(&dir).unwrap();
        let leaf = object_reference(&node.conn, b"leaf", "text/plain");
        let parent = |node: &Node, name: &str| {
            let body = serde_json::to_vec(&serde_json::json!({"name": name, "leaf": leaf})).unwrap();
            object_reference(&node.conn, &body, "application/json")
        };
        let first = parent(&node, "first");
        let tx = node.conn.transaction().unwrap();
        let verified = Node::verify_unseen_closure_tx(&tx, &first, &node.seen).unwrap();
        tx.commit().unwrap();
        assert!(!node.seen.closure_seen(&leaf).unwrap(), "nothing is remembered before the commit");
        node.seen.remember_closures(verified);

        // Without its rows, only the memory can still vouch for the leaf.
        node.conn.execute("DELETE FROM node_control_closures WHERE digest=?1", [&leaf.digest.0]).unwrap();
        node.conn.execute("DELETE FROM objects WHERE digest=?1", [&leaf.digest.0]).unwrap();
        let second = parent(&node, "second");
        let seen = node.seen.clone();
        let mut node = Node::open(&dir).unwrap();
        let digest = std::slice::from_ref(&leaf.digest);
        assert!(node.held_object_digests(digest).unwrap().is_empty());
        node.share_object_memory(seen);
        assert!(node.held_object_digests(digest).unwrap().contains(&leaf.digest));
        let tx = node.conn.transaction().unwrap();
        assert!(Node::verify_admission_closure_tx(&tx, &second).is_err());
        Node::verify_unseen_closure_tx(&tx, &second, &node.seen).unwrap();
        let changed = ObjectRef { bytes: leaf.bytes + 1, ..leaf.clone() };
        assert!(Node::verify_unseen_closure_tx(&tx, &changed, &node.seen).is_err());

        let batch = |start: usize, count: usize| -> Vec<ObjectRef> {
            (start..start + count).map(|n| ObjectRef { digest: Digest(n.to_string()), ..leaf.clone() }).collect()
        };
        drop(tx);
        // A sender may skip a verified subtree, but not one whose root alone arrived.
        assert!(node.admission_subtree_held(&first).unwrap() && node.admission_subtree_held(&leaf).unwrap());
        assert!(!node.admission_subtree_held(&second).unwrap());
        // A leaf that no admission has verified yet: its length proves nothing.
        let damaged = object_reference(&node.conn, b"fresh", "text/plain");
        node.conn.execute("UPDATE objects SET bytes=x'0000000000' WHERE digest=?1", [&damaged.digest.0]).unwrap();
        assert!(node.admission_subtree_held(&damaged).unwrap());
        let body = serde_json::to_vec(&serde_json::json!({"leaf": damaged})).unwrap();
        let third = object_reference(&node.conn, &body, "application/json");
        let tx = node.conn.transaction().unwrap();
        assert!(Node::verify_unseen_closure_tx(&tx, &third, &node.seen).is_err());
        tx.commit().unwrap();
        assert!(!node.control_closure_present(&third).unwrap());
        for references in [batch(0, MAX_SEEN_OBJECTS + 1), batch(MAX_SEEN_OBJECTS + 1, 2)] {
            node.seen.remember_closures(references);
            let seen = node.seen.seen();
            assert!(seen.held.len() <= MAX_SEEN_OBJECTS && seen.closures.len() <= MAX_SEEN_OBJECTS);
        }
    }

    /// Schema 9 kept the objects of an admission inside its log entry. The
    /// upgrade stores them, for a committed and for an accepted one.
    #[test]
    fn objects_inside_schema_9_admissions_survive_the_upgrade() {
        use shenko_types::{authority::CommitAdmission, ids::{BranchId, ControllerEpoch, EntityId, RuntimeGeneration}};
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().join("node");
        let mut node = Node::open(&dir).unwrap();
        let bodies = ["committed", "accepted"].map(|name|
            serde_json::to_vec(&serde_json::json!({"name": name, "text": "again ".repeat(1000)})).unwrap());
        let entry = |index: u64, bytes: &Vec<u8>| {
            let reference = object_reference(&Connection::open_in_memory().and_then(|conn| {
                conn.execute_batch("CREATE TABLE objects(digest TEXT PRIMARY KEY,bytes BLOB NOT NULL)")?;
                Ok(conn)
            }).unwrap(), bytes, "application/json");
            let admission = CommitAdmission {
                schema_version: 1, subject_id: EntityId::new(), branch_id: BranchId::new(),
                conflict_key: format!("schema-9/{index}"), conflict_aliases: vec![], required_unconsumed: vec![],
                action_id: EntityId::new(), expected_parent: None, expected_head_revision: None,
                controller_epoch: ControllerEpoch(1), software_generation: RuntimeGeneration::default(),
                operation_id: None, attempt_id: None, payload_ref: reference.clone(),
            };
            let payload = crate::ControlAdmissionPayload {
                admission, objects: vec![CommitAdmissionObject { reference: reference.clone(), bytes: bytes.clone() }],
            };
            (reference.digest, ControlEntry { schema: 3, index, term: 1, kind: crate::ControlKind::Admission,
                payload: serde_json::to_value(payload).unwrap(), durability: None })
        };
        let (committed, first) = entry(1, &bodies[0]);
        let (accepted, second) = entry(2, &bodies[1]);
        let tx = node.conn.transaction().unwrap();
        tx.execute("INSERT INTO node_control_log(idx,term,kind,data) VALUES(1,1,'admission',?1)",
            [serde_json::to_string(&first).unwrap()]).unwrap();
        crate::election::set_state(&tx, "commit_index", &"1".to_string()).unwrap();
        let proposer = EntityId::new();
        let value = crate::AcceptedControl { ballot: crate::ControlBallot { term: 1, proposer }, configuration_revision: 1,
            configuration_digest: committed.clone(), prefix_digest: committed.clone(), entry: second };
        tx.execute("INSERT INTO node_control_acceptances VALUES(2,1,?1,?2,?3)",
            params![proposer.to_string(), accepted.0, serde_json::to_string(&value).unwrap()]).unwrap();
        tx.execute_batch("DROP TABLE node_control_closures; DROP TABLE node_control_object_chunks;
            DROP TABLE node_control_object_closures; DROP TABLE node_control_prefixes; DROP TABLE node_control_admission_keys;
            DROP INDEX node_control_kind_index; DROP INDEX node_control_admission_index;
            DROP INDEX node_control_acknowledgement_slot; ALTER TABLE objects DROP COLUMN compressed;
            PRAGMA user_version=9;").unwrap();
        tx.commit().unwrap();
        drop(node);

        for _ in 0..2 {
            let node = Node::open(&dir).unwrap();
            for (digest, body) in [(&committed, &bodies[0]), (&accepted, &bodies[1])] {
                assert_eq!(objects::read(&node.conn, digest).unwrap().as_ref(), Some(body));
                assert_eq!(&Digest::blake3(body), digest);
            }
        }
    }

    #[test]
    fn a_marker_written_before_the_upgrade_still_counts() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().join("node");
        let node = Node::open(&dir).unwrap();
        let old = object_reference(&node.conn, b"old", "text/plain");
        node.conn.execute("INSERT INTO node_control_object_closures(digest,media_type,bytes) VALUES(?1,'text/plain',3)",
            [&old.digest.0]).unwrap();
        node.conn.execute_batch("DROP TABLE node_control_closures; ALTER TABLE objects DROP COLUMN compressed; PRAGMA user_version=11;").unwrap();
        node.conn.execute("DELETE FROM meta WHERE k=?1", [LAST_OBJECT_MARKED_BY_DIGEST]).unwrap();
        drop(node);

        let mut node = Node::open(&dir).unwrap();
        assert!(node.control_closure_present(&old).unwrap());
        let body = serde_json::to_vec(&serde_json::json!({"old": old})).unwrap();
        let new = object_reference(&node.conn, &body, "application/json");
        assert!(!node.control_closure_present(&new).unwrap());
        let tx = node.conn.transaction().unwrap();
        Node::verify_admission_closure_tx(&tx, &new).unwrap();
        tx.commit().unwrap();
        assert!(node.control_closure_present(&new).unwrap());
        let marked: Vec<String> = node.conn.prepare("SELECT digest FROM node_control_closures").unwrap()
            .query_map([], |row| row.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(marked, [new.digest.0]);
    }

    #[test]
    fn admission_objects_deduplicate_aliases_and_cycles() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE objects(digest TEXT PRIMARY KEY,bytes BLOB NOT NULL,compressed INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE reads(digest TEXT PRIMARY KEY,count INTEGER NOT NULL);",
            )
            .unwrap();
        // The authorizer sees a statement when it is prepared.
        connection.set_prepared_statement_cache_capacity(0);
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted_reads = reads.clone();
        connection.authorizer(Some(move |context: rusqlite::hooks::AuthContext<'_>| {
            if matches!(context.action, rusqlite::hooks::AuthAction::Read {
                table_name: "objects",
                column_name: "digest"
            }) {
                counted_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            rusqlite::hooks::Authorization::Allow
        }));

        let leaf_bytes = br#"{"value":1}"#;
        let leaf = object_reference(&connection, leaf_bytes, "application/octet-stream");
        let mut nested = serde_json::Map::new();
        for _ in 0..96 {
            nested = serde_json::Map::from_iter([("child".to_owned(), serde_json::Value::Object(nested))]);
        }
        nested.insert("opaque".to_owned(), serde_json::to_value(&leaf).unwrap());
        let parent_bytes = serde_json::to_vec(&serde_json::Value::Object(nested)).unwrap();
        let parent = object_reference(&connection, &parent_bytes, "application/json");
        let root_value = serde_json::json!({
            "parent": parent,
            "repeated": [parent, parent, leaf],
            "leaf_json": leaf,
        });
        let root_bytes = serde_json::to_vec(&root_value).unwrap();
        let root = object_reference(&connection, &root_bytes, "application/problem+json");

        let objects = Node::admission_objects_conn(&connection, &root).unwrap();
        assert_eq!(objects.len(), 3);
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 3);

        let alias = ObjectRef {
            media_type: "application/json".to_owned(),
            ..leaf.clone()
        };
        let alias_root_bytes = serde_json::to_vec(&serde_json::json!({"alias": alias})).unwrap();
        let alias_root = object_reference(&connection, &alias_root_bytes, "application/json");
        let objects = Node::admission_objects_conn(&connection, &alias_root).unwrap();
        assert_eq!(objects.len(), 2);
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 5);
    }
}
