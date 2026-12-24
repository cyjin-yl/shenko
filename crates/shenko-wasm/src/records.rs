//! Read-only mounts whose files the host makes when the guest asks for them.
//!
//! A `MountMode::Records` mount has no host directory. Each preview1 call on it
//! goes to the [`RecordTree`] the caller of the run supplied, so nothing is
//! copied to disk. What the tree shows, and to whom, is the caller's decision.
use anyhow::{Context as _, Result};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The tree at one mount. A path is relative to the mount, uses `/` and is
/// already normalized; the mount itself is the empty path.
///
/// An error is a failed read of the source. The guest sees it as `EIO`, never
/// as a missing file.
pub trait RecordTree: Send + Sync {
    /// The names in one directory, in a fixed order. `None`: no such directory.
    fn list(&self, path: &str) -> Result<Option<Arc<Vec<RecordName>>>>;
    /// `None`: no such entry.
    fn stat(&self, path: &str) -> Result<Option<RecordStat>>;
    /// Bytes of one file from `offset`, at most `limit`. Fewer bytes than
    /// asked for mean the end of the file.
    fn read(&self, path: &str, offset: u64, limit: usize) -> Result<Vec<u8>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordName {
    pub name: String,
    pub directory: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordStat {
    pub directory: bool,
    /// Exactly the bytes a reader gets: programs seek and allocate by it.
    pub size: u64,
    /// Nanoseconds since 1970, or 0 when the source has no time.
    pub modified: u64,
}

/// The trees of one run by guest path.
#[derive(Clone, Default)]
pub struct RecordTrees(pub BTreeMap<String, Arc<dyn RecordTree>>);

impl RecordTrees {
    pub(crate) fn at(&self, guest_path: &str) -> Result<Arc<dyn RecordTree>> {
        self.0.get(guest_path).cloned().with_context(|| {
            format!("WASM_PROFILE_UNAVAILABLE: nothing serves the records mount {guest_path}")
        })
    }
}

impl std::fmt::Debug for RecordTrees {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// One host read. Most files are smaller, so a guest that reads in small
/// pieces still causes one request to the source.
pub(crate) const READ_BYTES: usize = 1024 * 1024;

/// An open file or directory of a records mount.
#[derive(Clone)]
pub(crate) struct RecordHandle {
    pub mount: usize,
    pub path: String,
    pub stat: RecordStat,
    pub cursor: u64,
    tree: Arc<dyn RecordTree>,
    /// The last piece read, and its offset.
    piece: Option<(u64, Arc<Vec<u8>>)>,
}

impl RecordHandle {
    pub fn open(mount: usize, tree: Arc<dyn RecordTree>, path: String) -> Result<Option<Self>> {
        let stat = tree.stat(&path)?;
        Ok(stat.map(|stat| Self { mount, path, stat, cursor: 0, tree, piece: None }))
    }

    pub fn list(&self) -> Result<Option<Arc<Vec<RecordName>>>> {
        self.tree.list(&self.path)
    }

    /// Fill `out` from `offset`; short only at the end of the file.
    pub fn read_at(&mut self, offset: u64, out: &mut [u8]) -> Result<usize> {
        let mut done = 0;
        while done < out.len() {
            let at = offset + done as u64;
            if at >= self.stat.size {
                break;
            }
            let start = at - at % READ_BYTES as u64;
            if self.piece.as_ref().is_none_or(|(held, _)| *held != start) {
                let bytes = self.tree.read(&self.path, start, READ_BYTES)?;
                self.piece = Some((start, Arc::new(bytes)));
            }
            let (_, bytes) = self.piece.as_ref().expect("piece just read");
            let rest = bytes.get((at - start) as usize..).unwrap_or_default();
            anyhow::ensure!(!rest.is_empty(), "record {} ended before its stated size", self.path);
            let count = rest.len().min(out.len() - done);
            out[done..done + count].copy_from_slice(&rest[..count]);
            done += count;
        }
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay_io::{ReplayBinding, ReplayIo, abi_identity};
    use crate::{BoundedOutputPipe, MemoryInputPipe, MountMode, MountSpec, WasiCommand, WasiRunOutcome, WasmRuntime};

    /// `/history/many` holds enough names for several readdir buffers;
    /// `/history/big` is longer than two host reads.
    struct Tree;
    const NAMES: usize = 300;

    fn byte(at: u64) -> u8 { (at % 251) as u8 }
    const BIG: u64 = 2 * READ_BYTES as u64 + 7;

    impl RecordTree for Tree {
        fn list(&self, path: &str) -> Result<Option<Arc<Vec<RecordName>>>> {
            let name = |name: String, directory| RecordName { name, directory };
            Ok(match path {
                "" => Some(Arc::new(vec![name("big".into(), false), name("many".into(), true)])),
                "many" => Some(Arc::new((0..NAMES).map(|n| name(format!("entry-{n:04}.md"), false)).collect())),
                _ => None,
            })
        }
        fn stat(&self, path: &str) -> Result<Option<RecordStat>> {
            let entry = |directory, size| Some(RecordStat { directory, size, modified: 0 });
            Ok(match path {
                "" | "many" => entry(true, 0),
                "big" => entry(false, BIG),
                _ => path.starts_with("many/").then_some(RecordStat { directory: false, size: 1, modified: 0 }),
            })
        }
        fn read(&self, path: &str, offset: u64, limit: usize) -> Result<Vec<u8>> {
            anyhow::ensure!(path == "big", "unexpected read of {path}");
            Ok((offset..BIG.min(offset + limit as u64)).map(byte).collect())
        }
    }

    /// A replay must not ask the tree for anything but its root.
    struct Gone;
    impl RecordTree for Gone {
        fn list(&self, _: &str) -> Result<Option<Arc<Vec<RecordName>>>> { anyhow::bail!("fresh list in replay") }
        fn stat(&self, path: &str) -> Result<Option<RecordStat>> {
            anyhow::ensure!(path.is_empty(), "fresh stat in replay");
            Ok(Some(RecordStat { directory: true, size: 0, modified: 0 }))
        }
        fn read(&self, _: &str, _: u64, _: usize) -> Result<Vec<u8>> { anyhow::bail!("fresh read in replay") }
    }

    struct Home(std::path::PathBuf);
    impl Home {
        fn new() -> Result<Self> {
            let home = std::env::temp_dir().join(format!("shenko-records-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&home)?;
            Ok(Self(home))
        }
        fn runtime(&self) -> Result<WasmRuntime> {
            WasmRuntime::with_mounts(vec![
                MountSpec::new(self.0.clone(), "/home", MountMode::ReadWrite, true, false),
                MountSpec::records("/history"),
            ])
        }
    }
    impl Drop for Home {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn run(home: &Home, tree: Arc<dyn RecordTree>, guest: &str, io: Option<ReplayIo>) -> Result<(WasiRunOutcome, Vec<u8>)> {
        let mut runtime = home.runtime()?;
        let out = BoundedOutputPipe::new(4 << 20);
        let mut command = WasiCommand::new(MemoryInputPipe::new(Vec::new()), out.clone(), std::io::empty());
        command.records.0.insert("/history".into(), tree);
        command.replay_io = io;
        let outcome = runtime.run_wasi_module(&wat::parse_str(guest)?, command)?;
        Ok((outcome, out.contents().to_vec()))
    }

    const IMPORTS: &str = r#"
        (import "wasi_snapshot_preview1" "path_open" (func $open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "fd_read" (func $read (param i32 i32 i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "fd_write" (func $write (param i32 i32 i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "fd_seek" (func $seek (param i32 i64 i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "fd_readdir" (func $readdir (param i32 i32 i32 i64 i32) (result i32)))
        (import "wasi_snapshot_preview1" "path_filestat_get" (func $stat (param i32 i32 i32 i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "path_unlink_file" (func $unlink (param i32 i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
        (memory (export "memory") 40)
        (func $must (param $got i32) (param $want i32) (param $code i32)
          (if (i32.ne (local.get $got) (local.get $want)) (then (call $exit (local.get $code)))))
        (data (i32.const 100) "bigmany.nope")"#;

    /// The whole file comes back in small reads, its stated size is where it
    /// ends, and every change is refused as read-only.
    #[test]
    fn a_program_reads_a_record_to_its_stated_size_and_cannot_change_it() -> Result<()> {
        let guest = format!(r#"(module {IMPORTS}
            (func (export "_start")
              ;; "." is how a C library asks for the mount itself.
              (call $must (call $stat (i32.const 4) (i32.const 1) (i32.const 107) (i32.const 1) (i32.const 200)) (i32.const 0) (i32.const 10))
              (call $must (i32.load8_u (i32.const 216)) (i32.const 3) (i32.const 11))
              (call $must (call $stat (i32.const 4) (i32.const 1) (i32.const 108) (i32.const 4) (i32.const 200)) (i32.const 44) (i32.const 12))
              (call $must (call $stat (i32.const 4) (i32.const 1) (i32.const 100) (i32.const 3) (i32.const 200)) (i32.const 0) (i32.const 13))
              ;; EROFS for create, write and unlink
              (call $must (call $open (i32.const 4) (i32.const 0) (i32.const 108) (i32.const 4) (i32.const 1) (i64.const 2) (i64.const 0) (i32.const 0) (i32.const 80)) (i32.const 69) (i32.const 14))
              (call $must (call $open (i32.const 4) (i32.const 0) (i32.const 100) (i32.const 3) (i32.const 0) (i64.const 64) (i64.const 0) (i32.const 0) (i32.const 80)) (i32.const 69) (i32.const 15))
              (call $must (call $unlink (i32.const 4) (i32.const 100) (i32.const 3)) (i32.const 69) (i32.const 16))
              (call $must (call $open (i32.const 4) (i32.const 0) (i32.const 100) (i32.const 3) (i32.const 0) (i64.const 6) (i64.const 0) (i32.const 0) (i32.const 80)) (i32.const 0) (i32.const 17))
              ;; the end is the stated size
              (call $must (call $seek (i32.load (i32.const 80)) (i64.const 0) (i32.const 2) (i32.const 88)) (i32.const 0) (i32.const 18))
              (call $must (i64.ne (i64.load (i32.const 88)) (i64.load (i32.const 232))) (i32.const 0) (i32.const 19))
              (call $must (call $seek (i32.load (i32.const 80)) (i64.const 0) (i32.const 0) (i32.const 88)) (i32.const 0) (i32.const 20))
              (i32.store (i32.const 0) (i32.const 1024))
              (block $end (loop $more
                (i32.store (i32.const 4) (i32.const 50000))
                (call $must (call $read (i32.load (i32.const 80)) (i32.const 0) (i32.const 1) (i32.const 8)) (i32.const 0) (i32.const 21))
                (br_if $end (i32.eqz (i32.load (i32.const 8))))
                (i32.store (i32.const 4) (i32.load (i32.const 8)))
                (call $must (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)) (i32.const 0) (i32.const 22))
                (br $more)))))"#);
        let (outcome, out) = run(&Home::new()?, Arc::new(Tree), &guest, None)?;
        assert_eq!(outcome, WasiRunOutcome::Exited(0));
        assert_eq!(out.len() as u64, BIG);
        assert!(out.iter().enumerate().all(|(at, value)| *value == byte(at as u64)));
        Ok(())
    }

    /// A directory longer than the guest's buffer is listed once, in order.
    #[test]
    fn a_program_lists_a_long_record_directory_page_by_page() -> Result<()> {
        let guest = format!(r#"(module {IMPORTS}
            (func (export "_start") (local $cookie i64) (local $at i32) (local $used i32) (local $name i32) (local $count i32)
              (call $must (call $open (i32.const 4) (i32.const 0) (i32.const 103) (i32.const 4) (i32.const 2) (i64.const 16384) (i64.const 0) (i32.const 0) (i32.const 80)) (i32.const 0) (i32.const 10))
              (loop $page
                (call $must (call $readdir (i32.load (i32.const 80)) (i32.const 1024) (i32.const 500) (local.get $cookie) (i32.const 84)) (i32.const 0) (i32.const 11))
                (local.set $used (i32.load (i32.const 84)))
                (local.set $at (i32.const 0))
                (block $cut (loop $entry
                  (br_if $cut (i32.gt_u (i32.add (local.get $at) (i32.const 24)) (local.get $used)))
                  (local.set $name (i32.load (i32.add (i32.const 1040) (local.get $at))))
                  (br_if $cut (i32.gt_u (i32.add (i32.add (local.get $at) (i32.const 24)) (local.get $name)) (local.get $used)))
                  (local.set $cookie (i64.load (i32.add (i32.const 1024) (local.get $at))))
                  (i32.store (i32.const 0) (i32.add (i32.const 1048) (local.get $at)))
                  (i32.store (i32.const 4) (local.get $name))
                  (call $must (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)) (i32.const 0) (i32.const 12))
                  (local.set $at (i32.add (i32.add (local.get $at) (i32.const 24)) (local.get $name)))
                  (br $entry)))
                (br_if $page (i32.eq (local.get $used) (i32.const 500))))))"#);
        let (outcome, out) = run(&Home::new()?, Arc::new(Tree), &guest, None)?;
        assert_eq!(outcome, WasiRunOutcome::Exited(0));
        let expected: String = (0..NAMES).map(|n| format!("entry-{n:04}.md")).collect();
        assert_eq!(String::from_utf8(out)?, expected);
        Ok(())
    }

    /// A recorded run replays from its transcript: the same bytes, without
    /// asking the records again.
    #[test]
    fn a_recorded_read_replays_without_the_records() -> Result<()> {
        let guest = format!(r#"(module {IMPORTS}
            (func (export "_start")
              (call $must (call $open (i32.const 4) (i32.const 0) (i32.const 100) (i32.const 3) (i32.const 0) (i64.const 6) (i64.const 0) (i32.const 0) (i32.const 80)) (i32.const 0) (i32.const 10))
              (i32.store (i32.const 0) (i32.const 1024))
              (i32.store (i32.const 4) (i32.const 4000))
              (call $must (call $read (i32.load (i32.const 80)) (i32.const 0) (i32.const 1) (i32.const 8)) (i32.const 0) (i32.const 11))
              (call $must (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)) (i32.const 0) (i32.const 12))))"#);
        let home = Home::new()?;
        let binding = ReplayBinding {
            module_blake3: blake3::hash(&wat::parse_str(&guest)?).to_hex().to_string(),
            abi: abi_identity(),
            environment_generation: String::new(),
            source_blake3: String::new(),
            invocation_blake3: home.runtime()?.invocation_digest(&[], &[])?,
            cell: "cell".into(),
            scope: "scope".into(),
        };
        let path = home.0.join("io");
        let (_, first) = run(&home, Arc::new(Tree), &guest, Some(ReplayIo::record(&path, &binding)?))?;
        let (outcome, second) = run(&home, Arc::new(Gone), &guest, Some(ReplayIo::replay(&path, &binding)?))?;
        assert_eq!(outcome, WasiRunOutcome::Exited(0));
        assert_eq!(first.len(), 4000);
        assert_eq!(first, second);
        Ok(())
    }
}
