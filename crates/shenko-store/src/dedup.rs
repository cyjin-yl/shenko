//! Eager content-addressed-store dedup keyed on logical event identity.
//!
//! The CAS is content-addressed: `write_object_bytes` reuses a file only when
//! the raw bytes hash to the same digest. A logical event written with volatile
//! transfer fields (a capture wall-clock, a ledger sequence, a per-process
//! incarnation, a source-local export order) therefore hashes differently and is
//! sealed again even though it proves the same fact. Over 21 days that produced
//! ~2M tiny rows-bundle objects.
//!
//! This module canonicalizes the objects whose volatile fields are *not*
//! load-bearing for a reader, derives a logical identity from the canonical
//! form, and lets the seal path merge a logically-identical object into the
//! canonical representative already sealed instead of writing a byte-distinct
//! duplicate. Codecs without a canonicalizer keep blake3(raw bytes): today's
//! content address, so there is no behaviour change for them.
//!
//! The index is a write-path memo, not a second source of truth. Content
//! addressing still decides what bytes exist; a lost or stale index only costs
//! one re-seal per logical identity, never correctness, because a hit re-checks
//! that the representative object is still present.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use shenko_types::object::{Digest, ObjectRef};

/// Durable sidecar name inside the CAS directory. CAS enumeration only
/// addresses two-lowercase-hex shard directories, so a top-level file here is
/// never mistaken for an object.
const INDEX_FILE: &str = "dedup-index.jsonl";

/// Manifest fields stripped from the canonical identity because no reader
/// validates them: they move on every re-write of an unchanged capture. The
/// source watermark (`high_water`) and the durable export order
/// (`source_snapshot_seq`) are transfer bookkeeping, not fact: every capture
/// allocates a fresh export order and re-reads the ledger watermark, so
/// keeping either would stop repeated captures of one unchanged read scope
/// from ever merging whenever an unrelated ledger commit lands in between -
/// the dominant production growth shape. Stripping them is safe because
/// nothing reads them back off a retained root: the admission evidence
/// carries the manifest fingerprint (which excludes them) and the head, and
/// the import-order guard consumes the export archive's own watermark, never
/// a retained root's.
const PREDECESSOR_VOLATILE_MANIFEST_FIELDS: &[&str] = &[
    "source_incarnation",
    "source_snapshot_seq",
    "created_at",
    "high_water",
];

/// One durable dedup mapping: a logical identity and the canonical object it
/// merges into.
#[derive(Debug, Serialize, Deserialize)]
struct DedupRecord {
    logical: Digest,
    object: ObjectRef,
}

/// Logical-identity digest for one object about to be sealed.
///
/// `content_digest` is already `blake3(data)`; codecs without a canonicalizer
/// reuse it so the common path does no extra hashing or parsing.
/// When a canonicalizer applies, the identity is a length-delimited tuple hash
/// of (namespace, codec_name, codec_major, media_type, canonical bytes): the
/// seal metadata is domain-separated into the key, so two canonicalizers
/// emitting byte-identical canonical payloads, or one codec sealed under a
/// different major or media type, can never collide onto one representative.
pub(crate) fn logical_identity(
    content_digest: &Digest,
    namespace: &str,
    codec_name: &str,
    codec_major: u32,
    media_type: &str,
    data: &[u8],
) -> Digest {
    let canonical = match (namespace, codec_name) {
        ("commit-authority", "store-control-predecessor") => canonical_predecessor(data),
        // A metadata probe re-sealed every renewal interval proves the same
        // binding capability; only its wall-clock receipt moves. The
        // authoritative time/expiry live in the eligibility state and chain
        // snapshot, so these leaf records collapse onto one canonical object.
        ("model-health", "model-health-observation") => canonical_health_observation(data),
        _ => None,
    };
    let Some(canonical) = canonical else {
        return content_digest.clone();
    };
    let mut preimage = Vec::new();
    push_len_prefixed(&mut preimage, namespace.as_bytes());
    push_len_prefixed(&mut preimage, codec_name.as_bytes());
    push_len_prefixed(&mut preimage, &codec_major.to_le_bytes());
    push_len_prefixed(&mut preimage, media_type.as_bytes());
    push_len_prefixed(&mut preimage, &canonical);
    Digest::blake3(&preimage)
}

/// Append one identity field as an 8-byte little-endian length followed by its
/// bytes, so field boundaries stay unambiguous whatever the field contains.
fn push_len_prefixed(preimage: &mut Vec<u8>, field: &[u8]) {
    preimage.extend_from_slice(&(field.len() as u64).to_le_bytes());
    preimage.extend_from_slice(field);
}

/// Canonical form of a control-predecessor root: the root JSON with the volatile
/// manifest transfer fields removed. Returns `None` when the bytes are not a
/// root-shaped JSON object, so the caller falls back to the content digest.
fn canonical_predecessor(data: &[u8]) -> Option<Vec<u8>> {
    let mut value: serde_json::Value = serde_json::from_slice(data).ok()?;
    let manifest = value.get_mut("manifest")?.as_object_mut()?;
    for field in PREDECESSOR_VOLATILE_MANIFEST_FIELDS {
        manifest.remove(*field);
    }
    serde_json::to_vec(&value).ok()
}

/// Canonical form of a model-health observation (a `BindingProbe`): the JSON
/// with the volatile wall-clock `observed_at` removed. Mirrors the timeless
/// probe signature computed in `runtime_model_health::retain_probe`. Returns
/// `None` for non-object JSON so the caller falls back to the content digest.
///
/// A `model-usability-evidence` record is deliberately NOT canonicalized: its
/// `observed_at` and `valid_until` are the authoritative freshness window read
/// back through `ModelUsabilityEvidence::is_fresh_at`, so each evidence record
/// keeps its own content address. Only the observation it references collapses.
fn canonical_health_observation(data: &[u8]) -> Option<Vec<u8>> {
    let mut value: serde_json::Value = serde_json::from_slice(data).ok()?;
    let object = value.as_object_mut()?;
    object.remove("observed_at");
    serde_json::to_vec(&value).ok()
}

/// In-memory logical-identity index backed by a durable JSONL sidecar.
///
/// Not thread-safe on its own; `ContentStore` guards it. Lazy-loaded on first
/// access so read-only inspection handles never touch the sidecar.
pub(crate) struct DedupIndex {
    base: PathBuf,
    path: PathBuf,
    entries: HashMap<Digest, ObjectRef>,
    loaded: bool,
}

impl DedupIndex {
    pub(crate) fn new(base: &Path) -> Self {
        Self {
            base: base.to_path_buf(),
            path: base.join(INDEX_FILE),
            entries: HashMap::new(),
            loaded: false,
        }
    }

    fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(_) => return,
        };
        for line in BufReader::new(file).lines() {
            let Ok(line) = line else { break };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            // A torn final line (crash mid-append) or a foreign line is skipped;
            // the mapping is a memo, so dropping one entry only re-seals once.
            let Ok(record) = serde_json::from_str::<DedupRecord>(line) else {
                continue;
            };
            let mut object = record.object;
            // A moved CAS directory must not leave stale absolute locators.
            if let Some(locator) = self.locator_for(&object.digest) {
                object.locator = format!("file://{}", locator.display());
            }
            self.entries.insert(record.logical, object);
        }
    }

    /// The shard path of a digest under the current base, mirroring
    /// `ContentStore::object_path`, or `None` for a non-canonical digest.
    fn locator_for(&self, digest: &Digest) -> Option<PathBuf> {
        let hex = digest.0.strip_prefix("blake3:")?;
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        Some(self.base.join(&hex[..2]).join(&hex[2..4]).join(hex))
    }

    /// The canonical object a logical identity merges into, if already sealed.
    pub(crate) fn get(&mut self, logical: &Digest) -> Option<ObjectRef> {
        self.ensure_loaded();
        self.entries.get(logical).cloned()
    }

    /// Record the canonical object a logical identity merges into, replacing
    /// any stale mapping - for example one whose representative GC removed -
    /// and append it durably. The sidecar is append-only and last-wins on
    /// reload, so a replacement supersedes the record it repairs.
    pub(crate) fn insert(&mut self, logical: Digest, object: ObjectRef) {
        self.ensure_loaded();
        self.entries.insert(logical.clone(), object.clone());
        let Ok(line) = serde_json::to_string(&DedupRecord { logical, object }) else {
            return;
        };
        // Best-effort durable append; the CAS write lease serializes writers.
        // A failed append only loses the memo, never correctness.
        if let Ok(mut file) = OpenOptions::new().append(true).create(true).open(&self.path) {
            let _ = file.write_all(line.as_bytes());
            let _ = file.write_all(b"\n");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_codec_keeps_the_content_digest() {
        let data = b"some opaque bytes";
        let content = Digest::blake3(data);
        assert_eq!(
            logical_identity(&content, "test", "raw", 1, "application/octet-stream", data),
            content
        );
    }

    #[test]
    fn predecessor_canonicalization_strips_all_transfer_bookkeeping() {
        // One frozen read scope re-written at two moments: the scope (head,
        // fingerprint, frozen rows) is identical and only the transfer-
        // bookkeeping manifest fields (wall clock, export order, watermark)
        // move.
        let scope_capture = |incarnation: &str, seq: i64, created_at: &str, high_water: i64| {
            serde_json::json!({
                "schema_version": 4,
                "head": {"agent_id": "agent"},
                "manifest": {
                    "source_incarnation": incarnation,
                    "source_snapshot_seq": seq,
                    "created_at": created_at,
                    "high_water": high_water,
                    "fingerprint": "blake3:stable",
                    "source_ledger_id": "ledger",
                },
                "rows": {"digest": "blake3:tree"},
            })
        };
        let canonical = |v: &serde_json::Value| {
            let bytes = serde_json::to_vec(v).unwrap();
            logical_identity(&Digest::blake3(&bytes), "commit-authority",
                "store-control-predecessor", 4, "application/json", &bytes)
        };
        let first = scope_capture("incarnation-a", 11, "2026-12-22T00:00:00Z", 900);
        let second = scope_capture("incarnation-b", 11, "2026-12-22T09:30:00Z", 900);
        // Raw bytes differ across the wall-clock change ...
        assert_ne!(Digest::blake3(&serde_json::to_vec(&first).unwrap()),
            Digest::blake3(&serde_json::to_vec(&second).unwrap()),
            "raw bytes must differ");
        // ... but the canonical identity is the same frozen scope.
        assert_eq!(canonical(&first), canonical(&second),
            "wall-clock receipt must not change the canonical identity");
        // A different durable export order is transfer bookkeeping: every
        // capture allocates a fresh one, so the same frozen scope at the same
        // watermark still merges onto one canonical representative.
        let later_order = scope_capture("incarnation-b", 12, "2026-12-22T09:30:00Z", 900);
        assert_eq!(canonical(&second), canonical(&later_order),
            "source_snapshot_seq is transfer bookkeeping, not identity");
        // A different source watermark is transfer bookkeeping too: nothing
        // reads a retained root's watermark back, so the same frozen scope
        // merges even when an unrelated ledger commit advanced it between
        // captures.
        let later_water = scope_capture("incarnation-b", 11, "2026-12-22T09:30:00Z", 4200);
        assert_eq!(canonical(&second), canonical(&later_water),
            "high_water is transfer bookkeeping, not identity");
        // A different frozen scope (a changed head) stays distinct.
        let mut different = second.clone();
        different["head"] = serde_json::json!({"agent_id": "other"});
        assert_ne!(canonical(&second), canonical(&different));
    }

    #[test]
    fn non_root_json_falls_back_to_the_content_digest() {
        let data = br#"{"not": "a predecessor"}"#;
        let content = Digest::blake3(data);
        assert_eq!(
            logical_identity(&content, "commit-authority", "store-control-predecessor", 4,
                "application/json", data),
            content
        );
    }

    /// Synthetic write-path measurement: N captures of the same frozen read
    /// scope whose raw bytes differ only in volatile transfer fields. Without
    /// logical dedup each byte-distinct root is its own CAS object; with it they
    /// merge into one canonical representative. Reports object count before vs
    /// after.
    #[test]
    fn seal_merges_logically_duplicate_roots_into_one_object() {
        let dir = tempfile::tempdir().unwrap();
        let cas = crate::cas::ContentStore::new(dir.path().to_path_buf()).unwrap();
        const CAPTURES: usize = 25;
        let mut raw_digests = Vec::with_capacity(CAPTURES);
        let mut sealed_digests = Vec::with_capacity(CAPTURES);
        for i in 0..CAPTURES {
            // Same head, same frozen tree and fingerprint; the transfer-
            // bookkeeping fields (export order, watermark, wall clock) move on
            // every capture, exactly as re-writes of one unchanged scope do
            // while unrelated ledger commits advance the watermark.
            let root = serde_json::json!({
                "schema_version": 4,
                "head": {"agent_id": "agent-1"},
                "manifest": {
                    "source_incarnation": format!("incarnation-{i}"),
                    "source_snapshot_seq": 7 + i,
                    "created_at": format!("2026-12-22T00:{i:02}:00Z"),
                    "high_water": 1000 + i,
                    "fingerprint": "blake3:stable-fingerprint",
                    "source_ledger_id": "ledger-1",
                },
                "row_count": 1,
                "rows": {"digest": "blake3:tree-root"},
            });
            let bytes = serde_json::to_vec(&root).unwrap();
            raw_digests.push(Digest::blake3(&bytes));
            let sealed = cas.seal_object(&bytes, "application/json", "commit-authority",
                "store-control-predecessor", 4).unwrap();
            sealed_digests.push(sealed.object.digest);
        }
        // "Before": the raw bytes are pairwise distinct, so content addressing
        // alone would seal one object per capture.
        let distinct_raw: std::collections::HashSet<&Digest> = raw_digests.iter().collect();
        assert_eq!(distinct_raw.len(), CAPTURES, "raw bytes must differ per capture");
        // "After": logical identity is identical, so every capture merges into
        // the first canonical representative.
        assert!(sealed_digests.windows(2).all(|pair| pair[0] == pair[1]),
            "logically duplicate roots must merge into one canonical digest");
        assert_eq!(count_object_files(dir.path()), 1,
            "CAS must hold exactly one merged object, not one per capture");
    }

    /// Write-path measurement for periodic health probes: N metadata probes
    /// that establish the same binding capability at different wall-clock
    /// times differ only in `observed_at`, so content addressing alone would
    /// seal one object per renewal interval. Logical dedup collapses them onto
    /// one canonical observation. Reports object count before vs after.
    #[test]
    fn seal_merges_repeated_health_observations_that_differ_only_in_time() {
        let dir = tempfile::tempdir().unwrap();
        let cas = crate::cas::ContentStore::new(dir.path().to_path_buf()).unwrap();
        const PROBES: usize = 20;
        let mut raw_digests = Vec::with_capacity(PROBES);
        let mut sealed_digests = Vec::with_capacity(PROBES);
        for i in 0..PROBES {
            // Same binding, usability and declaration; only the wall-clock
            // receipt moves, exactly as successive unchanged probes do.
            let observation = serde_json::json!({
                "binding": {"endpoint": "https://provider.example/v1", "model": "shared-model"},
                "observed_at": format!("2026-12-22T00:{i:02}:00Z"),
                "usability": "available",
                "reason": "metadata probe succeeded",
                "capabilities": null,
                "declaration": {"streaming": true},
                "snapshot": null,
            });
            let bytes = serde_json::to_vec(&observation).unwrap();
            raw_digests.push(Digest::blake3(&bytes));
            let sealed = cas.seal_object(&bytes, "application/json", "model-health",
                "model-health-observation", 1).unwrap();
            sealed_digests.push(sealed.object.digest);
        }
        // "Before": each renewal writes byte-distinct probe evidence.
        let distinct_raw: std::collections::HashSet<&Digest> = raw_digests.iter().collect();
        assert_eq!(distinct_raw.len(), PROBES, "raw probe bytes must differ per renewal");
        // "After": identical capability facts merge into one canonical object.
        assert!(sealed_digests.windows(2).all(|pair| pair[0] == pair[1]),
            "repeated health observations must merge into one canonical digest");
        assert_eq!(count_object_files(dir.path()), 1,
            "CAS must hold one canonical health observation, not one per probe");
    }

    /// Count published CAS object files (64-char lowercase-hex names), ignoring
    /// the dedup sidecar and any non-object entry.
    fn count_object_files(dir: &std::path::Path) -> usize {
        let mut count = 0;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(path) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(path) else { continue };
            for entry in entries.flatten() {
                let Ok(metadata) = entry.metadata() else { continue };
                if metadata.is_dir() {
                    stack.push(entry.path());
                    continue;
                }
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.len() == 64
                    && name.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                {
                    count += 1;
                }
            }
        }
        count
    }

    /// Object files (64-char lowercase-hex names) and their total bytes,
    /// ignoring the dedup sidecar and any non-object entry.
    fn cas_stats(dir: &std::path::Path) -> (usize, u64) {
        let mut files = 0;
        let mut bytes = 0;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(path) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(path) else { continue };
            for entry in entries.flatten() {
                let Ok(metadata) = entry.metadata() else { continue };
                if metadata.is_dir() {
                    stack.push(entry.path());
                    continue;
                }
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.len() == 64
                    && name.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                {
                    files += 1;
                    bytes += metadata.len();
                }
            }
        }
        (files, bytes)
    }

    /// Item-342 before/after measurement for one event class: seal the same
    /// byte-distinct events twice into separate stores — once with a
    /// canonicalizer-less codec (pure content addressing -> one object per
    /// event, the behaviour before this change) and once with the production
    /// codec (eager logical dedup -> one canonical object) — then report object
    /// count and bytes before vs after.
    fn measure_growth_reduction(name: &str, events: &[Vec<u8>], namespace: &str, codec: &str) {
        let before_dir = tempfile::tempdir().unwrap();
        let before_cas = crate::cas::ContentStore::new(before_dir.path().to_path_buf()).unwrap();
        for bytes in events {
            before_cas
                .seal_object(bytes, "application/json", namespace,
                    "measurement-no-canonicalizer", 1)
                .unwrap();
        }
        let (before_files, before_bytes) = cas_stats(before_dir.path());

        let after_dir = tempfile::tempdir().unwrap();
        let after_cas = crate::cas::ContentStore::new(after_dir.path().to_path_buf()).unwrap();
        for bytes in events {
            after_cas.seal_object(bytes, "application/json", namespace, codec, 1).unwrap();
        }
        let (after_files, after_bytes) = cas_stats(after_dir.path());

        eprintln!(
            "[item342] {name}: {} events | content-addressing-only: {before_files} objects, \
             {before_bytes} bytes | eager-dedup: {after_files} objects, {after_bytes} bytes",
            events.len()
        );
        assert_eq!(before_files, events.len(),
            "content addressing stores one object per byte-distinct event");
        assert_eq!(after_files, 1, "eager dedup merges into one canonical object");
    }

    /// Item 342 write-path growth-reduction measurement. Reports CAS object
    /// count and size before (content addressing alone) vs after (eager logical
    /// dedup) for repeated unchanged-scope captures and periodic health probes.
    #[test]
    fn item342_measures_growth_reduction_before_vs_after() {
        let captures: Vec<Vec<u8>> = (0..25)
            .map(|i| {
                serde_json::to_vec(&serde_json::json!({
                    "schema_version": 4,
                    "head": {"agent_id": "agent-1"},
                    "manifest": {
                        "source_incarnation": format!("incarnation-{i}"),
                        "source_snapshot_seq": 7 + i,
                        "created_at": format!("2026-12-22T00:{i:02}:00Z"),
                        "high_water": 1000 + i,
                        "fingerprint": "blake3:stable-fingerprint",
                        "source_ledger_id": "ledger-1",
                    },
                    "row_count": 1,
                    "rows": {"digest": "blake3:tree-root"},
                }))
                .unwrap()
            })
            .collect();
        let probes: Vec<Vec<u8>> = (0..20)
            .map(|i| {
                serde_json::to_vec(&serde_json::json!({
                    "binding": {"endpoint": "https://provider.example/v1", "model": "shared-model"},
                    "observed_at": format!("2026-12-22T00:{i:02}:00Z"),
                    "usability": "available",
                    "reason": "metadata probe succeeded",
                    "capabilities": null,
                    "declaration": {"streaming": true},
                    "snapshot": null,
                }))
                .unwrap()
            })
            .collect();
        measure_growth_reduction("repeated unchanged-scope captures", &captures,
            "commit-authority", "store-control-predecessor");
        measure_growth_reduction("periodic health observations", &probes,
            "model-health", "model-health-observation");
    }

    /// Review fix 2 regression: GC (`remove_object`) deletes a canonical
    /// representative but leaves the durable dedup mapping naming it. The next
    /// logically-duplicate seal must replace that stale mapping, so dedup
    /// recovers instead of missing and re-writing on every subsequent seal.
    #[test]
    fn a_gc_removed_representative_is_replaced_so_dedup_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let cas = crate::cas::ContentStore::new(dir.path().to_path_buf()).unwrap();
        // Byte-distinct roots that share one logical identity: same export
        // order, watermark, fingerprint and rows; only wall-clock moves.
        let root = |incarnation: &str, created_at: &str| {
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 4,
                "head": {"agent_id": "agent-1"},
                "manifest": {
                    "source_incarnation": incarnation,
                    "source_snapshot_seq": 7,
                    "created_at": created_at,
                    "high_water": 1000,
                    "fingerprint": "blake3:stable-fingerprint",
                    "source_ledger_id": "ledger-1",
                },
                "row_count": 1,
                "rows": {"digest": "blake3:tree-root"},
            }))
            .unwrap()
        };
        let first = cas
            .seal_object(&root("inc-0", "2026-12-22T00:00:00Z"), "application/json",
                "commit-authority", "store-control-predecessor", 4)
            .unwrap()
            .object
            .digest;
        // GC removes the representative object; the durable mapping still names it.
        assert!(cas.remove_object(&first).unwrap());
        // The next logically-duplicate seal misses the stale mapping, re-seals a
        // new representative and repoints the index at it.
        let second = cas
            .seal_object(&root("inc-1", "2026-12-22T09:00:00Z"), "application/json",
                "commit-authority", "store-control-predecessor", 4)
            .unwrap()
            .object
            .digest;
        assert_ne!(second, first, "a new representative replaces the removed one");
        // Dedup has recovered: a further duplicate hits the new representative
        // instead of writing yet another object.
        let third = cas
            .seal_object(&root("inc-2", "2026-12-22T18:00:00Z"), "application/json",
                "commit-authority", "store-control-predecessor", 4)
            .unwrap()
            .object
            .digest;
        assert_eq!(third, second, "dedup must recover after GC removes the representative");
        assert_eq!(count_object_files(dir.path()), 1,
            "only the recovered representative remains");
    }

    /// Review fix 1 regression: the logical-hit path must verify the
    /// representative's full bytes, not merely its existence. When the
    /// representative file is corrupted in place (still present, wrong
    /// content), the next logically-duplicate seal must reject the stale
    /// mapping, re-seal a correct representative and repair the index, so
    /// dedup recovers instead of returning the corrupted object.
    #[test]
    fn a_corrupted_representative_on_the_hit_path_is_rejected_and_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let cas = crate::cas::ContentStore::new(dir.path().to_path_buf()).unwrap();
        // Byte-distinct roots sharing one logical identity: same export
        // order, watermark, fingerprint and rows; only wall-clock moves.
        let root = |incarnation: &str, created_at: &str| {
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 4,
                "head": {"agent_id": "agent-1"},
                "manifest": {
                    "source_incarnation": incarnation,
                    "source_snapshot_seq": 7,
                    "created_at": created_at,
                    "high_water": 1000,
                    "fingerprint": "blake3:stable-fingerprint",
                    "source_ledger_id": "ledger-1",
                },
                "row_count": 1,
                "rows": {"digest": "blake3:tree-root"},
            }))
            .unwrap()
        };
        let first = cas
            .seal_object(&root("inc-0", "2026-12-22T00:00:00Z"), "application/json",
                "commit-authority", "store-control-predecessor", 4)
            .unwrap()
            .object
            .digest;
        assert_eq!(count_object_files(dir.path()), 1);
        // Corrupt the representative in place: same file name and length, one
        // byte different, so the size check passes but the digest check fails.
        let hex = first.0.strip_prefix("blake3:").unwrap();
        let path = dir.path().join(&hex[..2]).join(&hex[2..4]).join(hex);
        let mut corrupted = std::fs::read(&path).unwrap();
        corrupted[0] = corrupted[0].wrapping_add(1);
        std::fs::write(&path, corrupted).unwrap();
        // The next logically-duplicate seal must not return the corrupted
        // representative: verification fails, so it re-seals and repoints.
        let second = cas
            .seal_object(&root("inc-1", "2026-12-22T09:00:00Z"), "application/json",
                "commit-authority", "store-control-predecessor", 4)
            .unwrap()
            .object
            .digest;
        assert_ne!(second, first, "the corrupted representative must be replaced");
        // Dedup has recovered: a further duplicate hits the repaired
        // representative instead of writing yet another object.
        let third = cas
            .seal_object(&root("inc-2", "2026-12-22T18:00:00Z"), "application/json",
                "commit-authority", "store-control-predecessor", 4)
            .unwrap()
            .object
            .digest;
        assert_eq!(third, second, "dedup must hit the repaired representative");
        // The corrupted original remains on disk beside the repaired
        // representative; no third object was written.
        assert_eq!(count_object_files(dir.path()), 2);
    }

    /// Review-fix regression: the logical identity carries the seal metadata
    /// (namespace, codec, major, media type), so sealing identical canonical
    /// content under a different media type must not hit the earlier
    /// representative and hand back its media type.
    #[test]
    fn identical_content_sealed_under_another_media_type_is_not_a_hit() {
        let dir = tempfile::tempdir().unwrap();
        let cas = crate::cas::ContentStore::new(dir.path().to_path_buf()).unwrap();
        let root = serde_json::to_vec(&serde_json::json!({
            "schema_version": 4,
            "head": {"agent_id": "agent-1"},
            "manifest": {
                "source_incarnation": "inc-0",
                "source_snapshot_seq": 7,
                "created_at": "2026-12-22T00:00:00Z",
                "high_water": 1000,
                "fingerprint": "blake3:stable-fingerprint",
                "source_ledger_id": "ledger-1",
            },
            "row_count": 1,
            "rows": {"digest": "blake3:tree-root"},
        }))
        .unwrap();
        cas.seal_object(&root, "application/json", "commit-authority",
            "store-control-predecessor", 4).unwrap();
        let second = cas
            .seal_object(&root, "application/octet-stream", "commit-authority",
                "store-control-predecessor", 4)
            .unwrap()
            .object;
        assert_eq!(second.media_type, "application/octet-stream",
            "a logical hit must not reuse the representative's media type");
    }

    /// Review-fix regression: a model-usability-evidence record's
    /// `observed_at` and `valid_until` are the authoritative freshness window,
    /// so time-distinct evidence must not collapse onto one stale
    /// representative. Each evidence window keeps its own object.
    #[test]
    fn time_distinct_evidence_records_keep_their_own_window() {
        let dir = tempfile::tempdir().unwrap();
        let cas = crate::cas::ContentStore::new(dir.path().to_path_buf()).unwrap();
        let evidence = |observed_at: &str, valid_until: &str| {
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "profile_digest": "blake3:profile",
                "binding": {"endpoint": "https://provider.example/v1"},
                "source": "capability_probe",
                "outcome": "available",
                "observed_at": observed_at,
                "valid_until": valid_until,
                "original_ref": "blake3:fixed-canonical-observation",
                "generation_success_claimed": false,
            }))
            .unwrap()
        };
        let first = cas
            .seal_object(&evidence("2026-12-22T00:00:00Z", "2026-12-22T01:00:00Z"),
                "application/json", "model-health", "model-usability-evidence", 1)
            .unwrap()
            .object
            .digest;
        let second = cas
            .seal_object(&evidence("2026-12-22T02:00:00Z", "2026-12-22T03:00:00Z"),
                "application/json", "model-health", "model-usability-evidence", 1)
            .unwrap()
            .object
            .digest;
        assert_ne!(first, second,
            "a fresh evidence window must not merge onto the earlier representative");
        assert_eq!(count_object_files(dir.path()), 2,
            "one object per distinct evidence window");
    }
}