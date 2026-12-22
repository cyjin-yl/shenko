//! One background pass over objects that older versions left in the CAS.
//!
//! New objects are compact when they are sealed. This brings an existing
//! store to the same state, once:
//! - pages of codec-3 predecessor inventories are removed. Each action used
//!   to write a new list of every object in the store. No version writes them
//!   any more, closures do not follow them, and only an action that was never
//!   materialized still reads them. They are found from the roots that this
//!   store's own actions name, never by what a file looks like;
//! - large plain JSON records and retained executables become compact files.
//!
//! The pass stops between objects, keeps no state but its completion mark,
//! and starts over after an interruption; finished objects are skipped.

use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use shenko_types::object::{Digest, ObjectRef};

use crate::control_predecessor::{PAGED_INVENTORY_MAJOR, ROOT_CODEC};
use crate::roots::CasWriteLease;
use crate::store::Store;

const COMPLETE_MARK: &str = ".object-upkeep-1";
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
        let (roots, inventories_in_use) = self.inventory_roots()?;
        let mut report = ObjectUpkeepReport {
            inventories_in_use, ..Default::default()
        };
        if !inventories_in_use {
            for root in &roots {
                let finished = CasWriteLease::acquire(self.cas.base())
                    .and_then(|_lease| self.release_inventory(root, stopped, &mut report.released_pages));
                match finished {
                    Ok(true) => {}
                    Ok(false) => return Ok(Some(report)),
                    Err(error) => {
                        report.failed += 1;
                        tracing::warn!(digest = %root.digest, %error, "inventory pages left in place");
                    }
                }
            }
        }
        let mut large = Vec::new();
        let mut directory = PathBuf::new();
        let walked = self.cas.for_each_plain_object(|digest, path, metadata| {
            if path.parent() != Some(directory.as_path()) {
                directory = path.parent().map(PathBuf::from).unwrap_or_default();
                if stopped() { return Ok(false); }
                std::thread::sleep(PAUSE);
            }
            let bytes = metadata.len();
            if bytes < LARGE_BYTES { return Ok(true); }
            let mut head = Vec::with_capacity(256);
            std::fs::File::open(path)?.take(256).read_to_end(&mut head)?;
            if let Some(family) = family(&head) {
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

    /// Codec-3 roots named by this store's own actions, and whether one of
    /// them belongs to an action that was never materialized. An unfinished
    /// action whose root cannot be read counts as needing its inventory.
    fn inventory_roots(&self) -> Result<(Vec<ObjectRef>, bool)> {
        let actions: Vec<(String, bool)> = {
            let conn = self.ledger.conn.lock();
            let mut rows = conn.prepare(
                "SELECT json_extract(p.admission,'$.payload_ref.digest'), EXISTS(
                     SELECT 1 FROM control_materializations m WHERE m.action_id=p.action_id)
                 FROM control_prepared_transitions p
                 UNION SELECT json_extract(data,'$.admission.payload_ref.digest'), 1 FROM control_materializations")?;
            rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<rusqlite::Result<_>>()?
        };
        let (mut roots, mut in_use) = (Vec::new(), false);
        for (payload, finished) in actions {
            let predecessor = self.cas.read_object(&Digest(payload)).ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|envelope| serde_json::from_value::<ObjectRef>(envelope["predecessor_ref"].clone()).ok());
            match predecessor {
                Some(root) if root.codec.name == ROOT_CODEC && root.codec.major == PAGED_INVENTORY_MAJOR => {
                    in_use |= !finished;
                    roots.push(root);
                }
                Some(_) => {}
                None => in_use |= !finished,
            }
        }
        Ok((roots, in_use))
    }
}
