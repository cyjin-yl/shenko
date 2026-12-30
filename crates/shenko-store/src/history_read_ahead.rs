//! Bring the files of an object graph into memory, many at a time.
//!
//! This proves nothing and keeps nothing: the check that follows reads and
//! hashes every object itself, only without waiting for the disk each time.

use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use parking_lot::{Condvar, Mutex};
use shenko_types::object::{Digest, ObjectRef};

use crate::cas::ContentStore;
use crate::object_references::{ObjectKey, object_key};

/// Enough for a disk to choose the order of its seeks.
const READERS: usize = 8;

#[derive(Default)]
struct Front {
    /// Objects to read, and whether their references are followed.
    waiting: VecDeque<(Digest, bool)>,
    seen: HashSet<(ObjectKey, bool)>,
    reading: usize,
    read: usize,
}

impl Front {
    fn add(&mut self, digest: Digest, follow: bool) {
        if object_key(&digest).is_some_and(|key| self.seen.insert((key, follow))) {
            self.waiting.push_back((digest, follow));
        }
    }
}

/// Returns how many objects were read. Unreadable ones are left to the check.
pub(crate) fn read_ahead(cas: &ContentStore, root: &ObjectRef, cancelled: &(dyn Fn() -> bool + Sync)) -> usize {
    let mut front = Front::default();
    front.add(root.digest.clone(), true);
    run(cas, front, cancelled)
}

impl ContentStore {
    /// Bring these objects into memory, without what they refer to, before a
    /// caller reads them one after the other.
    pub fn read_objects_ahead<'a>(&self, objects: impl IntoIterator<Item = &'a ObjectRef>) {
        let mut front = Front::default();
        for object in objects { front.add(object.digest.clone(), false); }
        run(self, front, &|| false);
    }
}

fn run(cas: &ContentStore, front: Front, cancelled: &(dyn Fn() -> bool + Sync)) -> usize {
    let readers = if front.waiting.iter().any(|(_, follow)| *follow) { READERS } else { READERS.min(front.waiting.len()) };
    let front = Mutex::new(front);
    let changed = Condvar::new();
    std::thread::scope(|scope| {
        for _ in 1..readers {
            if std::thread::Builder::new().spawn_scoped(scope, || read(cas, &front, &changed, cancelled)).is_err() { break; }
        }
        read(cas, &front, &changed, cancelled);
    });
    front.into_inner().read
}

fn read(cas: &ContentStore, front: &Mutex<Front>, changed: &Condvar, cancelled: &(dyn Fn() -> bool + Sync)) {
    let mut state = front.lock();
    while !cancelled() {
        let Some((digest, follow)) = state.waiting.pop_front() else {
            if state.reading == 0 { break; }
            changed.wait_for(&mut state, Duration::from_millis(200));
            continue;
        };
        state.reading += 1;
        drop(state);
        let (mut objects, mut hints) = (Vec::new(), Vec::new());
        let read = if follow { scan(cas, &digest, &mut objects, &mut hints, cancelled) } else { cas.read_stored_files(&digest, cancelled) };
        // Most bare digests name no object. Looking for them reads directories.
        hints.retain(|hint| matches!(cas.object_len(hint), Ok(Some(_))));
        state = front.lock();
        for object in &objects { state.add(object.digest.clone(), crate::roots::expansion_of(object) != 0); }
        for hint in hints { state.add(hint, false); }
        state.reading -= 1;
        state.read += usize::from(read.is_ok());
        changed.notify_all();
    }
    changed.notify_all();
}

/// Fails at the next chunk once cancelled, so no large file delays a shutdown.
pub(crate) struct Stoppable<'a, R> {
    pub(crate) file: R,
    pub(crate) cancelled: &'a dyn Fn() -> bool,
}

impl<R: std::io::Read> std::io::Read for Stoppable<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if (self.cancelled)() { return Err(std::io::Error::other("read-ahead cancelled")); }
        self.file.read(buf)
    }
}

fn scan(cas: &ContentStore, digest: &Digest, objects: &mut Vec<ObjectRef>, hints: &mut Vec<Digest>,
    cancelled: &dyn Fn() -> bool,
) -> std::io::Result<()> {
    let mut file = Stoppable { file: cas.open_retained_object(digest)?, cancelled };
    crate::cognition::collect_references_from_json_stream(std::io::BufReader::new(&mut file), objects, hints);
    std::io::copy(&mut file, &mut std::io::sink()).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_below_an_object_is_read_once_and_a_stop_is_obeyed() {
        let temp = tempfile::tempdir().unwrap();
        let cas = ContentStore::new(temp.path().join("cas")).unwrap();
        let seal = |bytes: &[u8]| cas.seal_object(bytes, "application/json", "test", "generic", 1).unwrap().object;
        let leaf = seal(br#"{"leaf":true}"#);
        let bare = seal(b"[1]");
        let children: Vec<_> = (0..20).map(|n| seal(&serde_json::to_vec(
            &serde_json::json!({"n": n, "leaf": leaf, "bare": bare.digest, "nothing": Digest::blake3(b"absent")})).unwrap())).collect();
        let root = seal(&serde_json::to_vec(&children).unwrap());
        assert_eq!(read_ahead(&cas, &root, &|| false), 23);
        assert_eq!(read_ahead(&cas, &root, &|| true), 0);
        cas.read_objects_ahead([]);
        cas.read_objects_ahead(&children);
    }
}
