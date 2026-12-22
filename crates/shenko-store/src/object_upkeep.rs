//! One background pass over objects that older versions left in the CAS.
//!
//! New objects are compact when they are sealed. This brings an existing
//! store to the same state, once:
//! - pages of codec-3 predecessor inventories are removed. Each action used
//!   to write a new list of every object in the store. No version writes them
//!   any more, closures do not follow them, and only an action that was never
//!   materialized still reads them;
//! - large plain JSON records and retained executables become compact files.
//!
//! The pass stops between objects, keeps no state but its completion mark,
//! and starts over after an interruption; finished objects are skipped.

use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use rusqlite::params;
use shenko_types::authority::CommitAdmission;
use shenko_types::object::{Digest, ObjectRef};

use crate::control_predecessor::{PAGED_INVENTORY_MAJOR, ROOT_CODEC};
use crate::roots::CasWriteLease;
use crate::store::Store;

const COMPLETE_MARK: &str = ".object-upkeep-1";
const PAGE_PREFIX: &[u8] = br#"{"schema_version":1,"kind":"inventory","entries":["#;
/// A page holds at most 32 digests or 16 child references.
const PAGE_BYTES: u64 = 16 * 1024;
const LARGE_BYTES: u64 = 64 * 1024;
/// Leave the disk to the running subject between directories and objects.
const PAUSE: Duration = Duration::from_millis(2);

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ObjectUpkeepReport {
    pub released_pages: u64,
    pub converted: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// Objects left as they were because reading or writing them failed.
    pub failed: u64,
    /// An unfinished action still needs its inventory, so none was removed.
    pub inventories_in_use: bool,
    pub complete: bool,
}

struct Large {
    family: String,
    modified: SystemTime,
    digest: Digest,
    bytes: u64,
}

/// Objects of one kind share their first field names.
fn family(head: &[u8]) -> Option<String> {
    if head.starts_with(b"\x7fELF") { return Some(crate::cas::EXECUTABLE_FAMILY.into()); }
    // Only this program's own versioned records, never captured documents.
    if !head.starts_with(br#"{"schema_version":"#) { return None; }
    let text = String::from_utf8_lossy(head);
    let mut names = text.split('"').skip(1).step_by(2);
    let names: Vec<&str> = names.by_ref().take(4).collect();
    Some(format!("stored/{}", names.join(",")))
}

impl Store {
    /// Run the pass unless this store already completed it.
    pub fn convert_stored_objects(&self, stopped: &dyn Fn() -> bool) -> Result<Option<ObjectUpkeepReport>> {
        let mark = self.cas.base().join(COMPLETE_MARK);
        if mark.exists() { return Ok(None); }
        let mut report = ObjectUpkeepReport {
            inventories_in_use: self.inventory_still_needed()?, ..Default::default()
        };
        let mut large = Vec::new();
        let mut directory = PathBuf::new();
        let walked = self.cas.for_each_plain_object(|digest, path, metadata| {
            if path.parent() != Some(directory.as_path()) {
                directory = path.parent().map(PathBuf::from).unwrap_or_default();
                if stopped() { return Ok(false); }
                std::thread::sleep(PAUSE);
            }
            let bytes = metadata.len();
            if (PAGE_BYTES..LARGE_BYTES).contains(&bytes) { return Ok(true); }
            let mut head = Vec::with_capacity(256);
            std::fs::File::open(path)?.take(256).read_to_end(&mut head)?;
            if bytes < PAGE_BYTES {
                if !report.inventories_in_use && head.starts_with(PAGE_PREFIX) {
                    // Losing an unlink in a crash only leaves the page for
                    // the next pass, so no directory sync is needed.
                    std::fs::remove_file(path)?;
                    report.released_pages += 1;
                }
            } else if let Some(family) = family(&head) {
                large.push(Large { family, modified: metadata.modified()?, digest, bytes });
            }
            Ok(true)
        })?;
        if !walked { return Ok(Some(report)); }
        // Neighbours in time are the closest in content.
        large.sort_by(|a, b| (&a.family, a.modified, &a.digest.0).cmp(&(&b.family, b.modified, &b.digest.0)));
        for object in large {
            if stopped() { return Ok(Some(report)); }
            let converted = CasWriteLease::acquire(self.cas.base())
                .and_then(|_lease| Ok(self.cas.compact_stored(&object.digest, &object.family)?));
            match converted {
                Ok(Some(after)) => {
                    report.converted += 1;
                    report.bytes_before += object.bytes;
                    report.bytes_after += after;
                }
                Ok(None) => {}
                Err(error) => {
                    report.failed += 1;
                    tracing::warn!(digest = %object.digest, %error, "stored object left in its plain form");
                }
            }
            std::thread::sleep(PAUSE);
        }
        report.complete = !report.inventories_in_use && report.failed == 0;
        if report.complete { std::fs::write(&mark, serde_json::to_vec(&report)?)?; }
        Ok(Some(report))
    }

    /// Whether a prepared action that never reached its materialization was
    /// sealed with a paged inventory. An unreadable one counts as needing it.
    fn inventory_still_needed(&self) -> Result<bool> {
        let conn = self.ledger.conn.lock();
        let mut rows = conn.prepare(
            "SELECT p.admission FROM control_prepared_transitions p WHERE NOT EXISTS(
                 SELECT 1 FROM control_materializations m WHERE m.action_id=p.action_id)")?;
        for admission in rows.query_map(params![], |row| row.get::<_, String>(0))? {
            let admission: CommitAdmission = serde_json::from_str(&admission?)?;
            let predecessor = self.cas.read_object(&admission.payload_ref.digest).ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|envelope| serde_json::from_value::<ObjectRef>(envelope["predecessor_ref"].clone()).ok());
            if predecessor.is_none_or(|object|
                object.codec.name == ROOT_CODEC && object.codec.major == PAGED_INVENTORY_MAJOR)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
