//! Predecessor closures that this process already checked completely.
//!
//! Sealing, reading and applying one child observation each ask for the
//! closure of the same admitted predecessors. Checking it reads and hashes
//! thousands of objects, seconds of work under the installation lock. The
//! answer depends only on the stored files, so it is kept with their
//! identities: a changed, replaced or removed file, or an object that appeared
//! under a digest that had none, makes the next request check everything again.

use std::collections::BTreeSet;
#[cfg(unix)]
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::SystemTime;

use shenko_types::native_evidence::NativeEvidenceObjectIdentity;
use shenko_types::object::ObjectRef;

use crate::cas::ContentStore;
use crate::object_references::ObjectKey;

pub(crate) type DeclaredObjects = BTreeSet<NativeEvidenceObjectIdentity>;

/// Children settle interleaved, each with predecessors of its own.
#[cfg(unix)]
const ENTRIES: usize = 4;

#[cfg(unix)]
struct Checked {
    predecessors: Vec<NativeEvidenceObjectIdentity>,
    declared: Arc<DeclaredObjects>,
    files: HashMap<shenko_types::object::Digest, crate::cas::SyncedLink>,
    absent: Vec<ObjectKey>,
}

#[derive(Default)]
pub(crate) struct PredecessorMemo {
    #[cfg(unix)]
    kept: parking_lot::Mutex<VecDeque<Arc<Checked>>>,
}

#[cfg(unix)]
fn identities(references: &[ObjectRef]) -> Vec<NativeEvidenceObjectIdentity> {
    references.iter().map(NativeEvidenceObjectIdentity::from).collect()
}

#[cfg(unix)]
impl PredecessorMemo {
    pub(crate) fn get(&self, cas: &ContentStore, predecessors: &[ObjectRef]) -> Option<Arc<DeclaredObjects>> {
        let predecessors = identities(predecessors);
        let checked = self.kept.lock().iter().find(|checked| checked.predecessors == predecessors)?.clone();
        let unchanged = checked.files.iter().all(|(digest, file)| cas.stored_identity(digest).as_ref() == Some(file))
            && checked.absent.iter().all(|key| matches!(cas.object_len(&crate::object_references::key_digest(key)), Ok(None)));
        if !unchanged {
            self.kept.lock().retain(|kept| !Arc::ptr_eq(kept, &checked));
            return None;
        }
        Some(checked.declared.clone())
    }

    /// `started` is a time before the check read its first file. A file that
    /// changed since may differ from what was read, so nothing is kept then.
    pub(crate) fn remember(
        &self, cas: &ContentStore, predecessors: &[ObjectRef], declared: Arc<DeclaredObjects>,
        absent: Vec<ObjectKey>, started: SystemTime,
    ) {
        let mut files = HashMap::new();
        for object in declared.iter() {
            if files.contains_key(&object.digest) { continue; }
            let Some(stored) = cas.stored_files(&object.digest) else { return; };
            if !stored.iter().all(|(_, file)| file.settled_before(started)) { return; }
            files.extend(stored);
        }
        let checked = Arc::new(Checked { predecessors: identities(predecessors), declared, files, absent });
        let mut kept = self.kept.lock();
        kept.retain(|other| other.predecessors != checked.predecessors);
        if kept.len() == ENTRIES { kept.pop_front(); }
        kept.push_back(checked);
    }
}

/// Files have no such identity here, so every request checks again.
#[cfg(not(unix))]
impl PredecessorMemo {
    pub(crate) fn get(&self, _: &ContentStore, _: &[ObjectRef]) -> Option<Arc<DeclaredObjects>> { None }

    pub(crate) fn remember(
        &self, _: &ContentStore, _: &[ObjectRef], _: Arc<DeclaredObjects>, _: Vec<ObjectKey>, _: SystemTime,
    ) {}
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use shenko_types::object::Digest;

    #[test]
    fn an_unchanged_predecessor_is_checked_once_and_any_change_checks_it_again() {
        let temp = tempfile::tempdir().unwrap();
        let cas = ContentStore::new(temp.path().join("cas")).unwrap();
        let seal = |bytes: &[u8]| cas.seal_object(bytes, "application/json", "test", "generic", 1).unwrap().object;
        let hint = Digest::blake3(b"[]");
        let child = seal(br#"{"child":true}"#);
        let root = seal(&serde_json::to_vec(&serde_json::json!({"child": child, "hint": hint})).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(60));
        let roots = [root];
        let walk = || {
            let before = cas.payload_read_bytes();
            let result = crate::roots::object_closure_increment_with_limits(&cas, &[], &roots, 16, 1 << 20, |_, _| {});
            (result.is_ok(), cas.payload_read_bytes() - before)
        };
        // A cold E1 preflight populates the same memo as final admission.
        let before = cas.payload_read_bytes();
        crate::roots::verified_predecessors(&cas, &roots).unwrap();
        let complete = cas.payload_read_bytes() - before;
        assert!(complete > 0);
        assert_eq!(walk(), (true, 0));
        // A digest that named nothing now names an object.
        seal(b"[]");
        assert_eq!(walk(), (true, complete + 2));
        std::thread::sleep(std::time::Duration::from_millis(60));
        walk();
        assert_eq!(walk(), (true, 0));
        let path = cas.verified_object_path(&child).unwrap();
        std::fs::write(&path, br#"{"child":!!!!}"#).unwrap();
        assert!(!walk().0);
        std::fs::remove_file(&path).unwrap();
        assert!(!walk().0);
    }

    #[test]
    fn a_large_object_is_read_again_only_when_a_file_that_stores_it_changed() {
        let temp = tempfile::tempdir().unwrap();
        let cas = ContentStore::new(temp.path().join("cas")).unwrap();
        let text: String = (0..40_000).map(|n| format!("{n:x}")).collect();
        let root = cas.seal_object(&serde_json::to_vec(&serde_json::json!({"plan": text})).unwrap(),
            "application/json", "test", "generic", 1).unwrap().object;
        let walk = |root: &ObjectRef| {
            let before = cas.payload_read_bytes();
            let missing = crate::roots::object_closure_with(&cas, std::slice::from_ref(root), |_, _| {}).missing.len();
            (missing, cas.payload_read_bytes() - before)
        };
        assert_eq!(walk(&root), (0, root.bytes));
        assert_eq!(walk(&root), (0, 0));
        assert_eq!(walk(&ObjectRef { bytes: root.bytes + 1, ..root.clone() }).0, 1);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(cas.verified_object_path(&root).unwrap(), b"other").unwrap();
        assert_eq!(walk(&root).0, 1);
    }
}
