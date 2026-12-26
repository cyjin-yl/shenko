//! Unified DB-backed subject home tests (`<data-dir>/home.sqlite3`):
//!
//! 1. Real WASI preview1 writes under `/home` (including `.config/gh/hosts.yml`,
//!    `.config/mail/accounts.json`, and regular notes) persist immediately into
//!    `home.sqlite3` with `is_secret_excluded` classification, and external DB
//!    updates (simulating MicroVM `$HOME` token refreshes) are immediately
//!    observed by subsequent WASI runs.
//! 2. `HomeCheckpointStore::capture` excludes credential/login paths per
//!    Decision 0015 §8 (listing only path names, never sealing secret bytes into
//!    CAS) and `HomeCheckpointStore::restore` restores non-secret files while
//!    preserving live credentials on disk and in `home.sqlite3`.
//! 3. Read-only WASI runs never create or mutate `home.sqlite3`.

use anyhow::{Result, ensure};
use shenko_store::{HOME_DB_FILENAME, HomeDb, cas::ContentStore};
use shenko_types::ids::EntityId;
use shenko_wasm::checkpoint::HomeCheckpointStore;
use shenko_wasm::{HOME_GUEST_PATH, MountMode, MountSpec, WasiCommand, WasiRunOutcome, WasmRuntime};
use std::fs;
use std::path::PathBuf;
use wasmtime_wasi::p2::pipe::MemoryOutputPipe;

fn temp_data_dir(tag: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!(
        "shenko-unified-home-{tag}-{}",
        EntityId::new()
    ));
    fs::create_dir_all(dir.join("home"))?;
    fs::create_dir_all(dir.join("memory"))?;
    dir.canonicalize().map_err(Into::into)
}

/// Real WASI preview1 guest that creates `.config/gh`, `.config/mail`, writes
/// `.config/gh/hosts.yml`, `.config/mail/accounts.json`, and `notes.txt`, then
/// closes every fd cleanly.
const WRITE_CREDS_AND_NOTES_WAT: &str = r#"
(module
  (import "wasi_snapshot_preview1" "path_create_directory"
    (func $mkdir (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_open"
    (func $open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write"
    (func $write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_close"
    (func $close (param i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (memory (export "memory") 1)

  (data (i32.const 100) ".config")
  (data (i32.const 120) ".config/gh")
  (data (i32.const 140) ".config/mail")
  (data (i32.const 160) ".config/gh/hosts.yml")
  (data (i32.const 200) ".config/mail/accounts.json")
  (data (i32.const 240) "notes.txt")

  (data (i32.const 300) "github.com:\n  oauth_token: demo-wasi-v1\n")
  (data (i32.const 360) "{\"account\":\"demo-user\"}\n")
  (data (i32.const 400) "subject-note-v1\n")

  (func $write_file (param $path_ptr i32) (param $path_len i32) (param $body_ptr i32) (param $body_len i32)
    (i32.store (i32.const 600) (local.get $body_ptr))
    (i32.store (i32.const 604) (local.get $body_len))
    (if (i32.ne
      (call $open
        (i32.const 3) (i32.const 0)
        (local.get $path_ptr) (local.get $path_len)
        (i32.const 9) ;; CREAT | TRUNC
        (i64.const 64) (i64.const 0) (i32.const 0)
        (i32.const 612))
      (i32.const 0))
      (then (call $exit (i32.const 61))))
    (if (i32.ne
      (call $write (i32.load (i32.const 612)) (i32.const 600) (i32.const 1) (i32.const 616))
      (i32.const 0))
      (then (call $exit (i32.const 62))))
    (if (i32.ne (call $close (i32.load (i32.const 612))) (i32.const 0))
      (then (call $exit (i32.const 63))))
  )

  (func (export "_start")
    (drop (call $mkdir (i32.const 3) (i32.const 100) (i32.const 7)))
    (drop (call $mkdir (i32.const 3) (i32.const 120) (i32.const 10)))
    (drop (call $mkdir (i32.const 3) (i32.const 140) (i32.const 12)))
    (call $write_file (i32.const 160) (i32.const 20) (i32.const 300) (i32.const 40))
    (call $write_file (i32.const 200) (i32.const 26) (i32.const 360) (i32.const 24))
    (call $write_file (i32.const 240) (i32.const 9)  (i32.const 400) (i32.const 16))
  )
)
"#;

/// Real WASI preview1 guest that reads `/home/.config/gh/hosts.yml` and writes
/// its contents to stdout.
const READ_GH_HOSTS_WAT: &str = r#"
(module
  (import "wasi_snapshot_preview1" "path_open"
    (func $open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_read"
    (func $read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write"
    (func $write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (memory (export "memory") 1)
  (data (i32.const 100) ".config/gh/hosts.yml")
  (func (export "_start")
    (i32.store (i32.const 300) (i32.const 400))
    (i32.store (i32.const 304) (i32.const 256))
    (if (i32.ne
      (call $open
        (i32.const 3) (i32.const 0) (i32.const 100) (i32.const 20)
        (i32.const 0) (i64.const 2) (i64.const 0) (i32.const 0) (i32.const 312))
      (i32.const 0))
      (then (call $exit (i32.const 71))))
    (if (i32.ne
      (call $read (i32.load (i32.const 312)) (i32.const 300) (i32.const 1) (i32.const 316))
      (i32.const 0))
      (then (call $exit (i32.const 72))))
    (i32.store (i32.const 304) (i32.load (i32.const 316)))
    (if (i32.ne
      (call $write (i32.const 1) (i32.const 300) (i32.const 1) (i32.const 320))
      (i32.const 0))
      (then (call $exit (i32.const 73))))
  )
)
"#;

#[test]
fn wasi_writes_persist_to_home_db_and_reflect_external_updates() -> Result<()> {
    let data_dir = temp_data_dir("wasi-roundtrip")?;
    let home_dir = data_dir.join("home");
    let db_path = data_dir.join(HOME_DB_FILENAME);

    let home_mount = || MountSpec::new(home_dir.clone(), HOME_GUEST_PATH, MountMode::ReadWrite, true, false);

    // 1. Real WASI guest writes gh/mail credentials + regular notes into /home.
    let mut writer = WasmRuntime::with_mounts(vec![home_mount()])?;
    let outcome = writer.run_wasi_module(
        WRITE_CREDS_AND_NOTES_WAT.as_bytes(),
        WasiCommand::new(std::io::empty(), std::io::empty(), std::io::empty()),
    )?;
    ensure!(outcome == WasiRunOutcome::Exited(0), "writer exited {outcome:?}");

    // 2. Immediately persisted in <data-dir>/home.sqlite3 with Decision 0015 §8 tags.
    ensure!(db_path.is_file(), "home.sqlite3 was not created next to home/");
    let mut db = HomeDb::open(&db_path)?;
    let gh = db.get(".config/gh/hosts.yml")?.expect("gh hosts persisted in DB");
    let mail = db.get(".config/mail/accounts.json")?.expect("mail config persisted in DB");
    let notes = db.get("notes.txt")?.expect("notes persisted in DB");
    ensure!(gh.is_secret_excluded, ".config/gh/hosts.yml must be secret-excluded");
    ensure!(mail.is_secret_excluded, ".config/mail/accounts.json must be secret-excluded");
    ensure!(!notes.is_secret_excluded, "notes.txt must not be secret-excluded");
    ensure!(
        gh.content_blob.as_deref() == Some(b"github.com:\n  oauth_token: demo-wasi-v1\n".as_slice())
    );

    let refreshed = b"refreshed";
    if std::env::var_os("SHENKO_QEMU_HOME_E2E").as_deref() == Some(std::ffi::OsStr::new("1")) {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../plugins/tests/qemu_home_roundtrip.py");
        let status = std::process::Command::new("python3")
            .args(["-I", "-B"]).arg(fixture).arg(&data_dir).status()?;
        ensure!(status.success(), "QEMU home roundtrip failed");
        let row = db.get(".config/gh/hosts.yml")?.expect("guest refresh in DB");
        ensure!(row.is_secret_excluded && row.content_blob.as_deref() == Some(refreshed.as_slice()));
    } else {
        db.put_file(".config/gh/hosts.yml", refreshed, 0o600, gh.mtime_ms + 5_000)?;
    }

    // 4. Next WASI run immediately observes the refreshed token through /home preopen.
    let mut reader = WasmRuntime::with_mounts(vec![home_mount()])?;
    let stdout = MemoryOutputPipe::new(4096);
    let read_outcome = reader.run_wasi_module(
        READ_GH_HOSTS_WAT.as_bytes(),
        WasiCommand::new(std::io::empty(), stdout.clone(), std::io::empty()),
    )?;
    ensure!(read_outcome == WasiRunOutcome::Exited(0), "reader exited {read_outcome:?}");
    ensure!(
        stdout.contents().as_ref() == refreshed,
        "WASI guest did not observe DB-refreshed credentials"
    );

    fs::remove_dir_all(&data_dir).ok();
    Ok(())
}

#[test]
fn checkpoint_excludes_secret_paths_and_restore_preserves_live_credentials() -> Result<()> {
    let data_dir = temp_data_dir("checkpoint-secrets")?;
    let home_dir = data_dir.join("home");
    let memory_dir = data_dir.join("memory");
    let cas = ContentStore::new(data_dir.join("cas"))?;
    let installation = EntityId::new();

    // Seed baseline non-secret state and live credentials.
    fs::write(home_dir.join("notes.txt"), b"baseline-note\n")?;
    fs::create_dir_all(home_dir.join(".config/gh"))?;
    fs::create_dir_all(home_dir.join(".config/mail"))?;
    fs::create_dir_all(home_dir.join(".ssh"))?;
    let gh_secret = b"github.com:\n  oauth_token: live-secret-never-in-cas\n";
    let ssh_secret = b"PRIVATE-KEY-NEVER-IN-CAS\n";
    fs::write(home_dir.join(".config/gh/hosts.yml"), gh_secret)?;
    fs::write(home_dir.join(".config/mail/accounts.json"), b"{\"pass\":\"secret\"}\n")?;
    fs::write(home_dir.join(".ssh/id_ed25519"), ssh_secret)?;
    fs::write(memory_dir.join("doc.md"), b"# memory\n")?;

    // Also sync into home.sqlite3 so restore reconciliation is verified end-to-end.
    let mut home_db = HomeDb::open(data_dir.join(HOME_DB_FILENAME))?;
    home_db.sync_bidirectional(&home_dir)?;

    let store = HomeCheckpointStore::new(
        &cas,
        &data_dir,
        installation,
        vec![
            (HOME_GUEST_PATH.to_string(), home_dir.clone()),
            ("/memory".to_string(), memory_dir.clone()),
        ],
    )?;
    fs::write(home_dir.join("later-private"), b"old")?;
    let baseline = store.capture("baseline with live credentials")?;
    home_db.add_secret_exclude_prefix("later-private")?;
    fs::write(home_dir.join("later-private"), b"live")?;
    let home_tree = &baseline.manifest.mounts[HOME_GUEST_PATH];

    // Decision 0015 §8: secrets are listed by path name only and NEVER sealed into entries/CAS.
    ensure!(home_tree.entries.contains_key("notes.txt"));
    ensure!(!home_tree.entries.keys().any(|k| k.starts_with(".ssh") || k.starts_with(".config/gh") || k.starts_with(".config/mail")));
    ensure!(home_tree.excluded_secret_paths.contains(&".ssh".to_string()));
    ensure!(home_tree.excluded_secret_paths.contains(&".config/gh".to_string()));
    ensure!(home_tree.excluded_secret_paths.contains(&".config/mail".to_string()));
    ensure!(
        !cas.object_exists(&shenko_types::object::Digest::blake3(gh_secret)),
        "gh secret bytes must never enter CAS"
    );
    ensure!(
        !cas.object_exists(&shenko_types::object::Digest::blake3(ssh_secret)),
        "ssh secret bytes must never enter CAS"
    );

    // Mutate non-secret notes AND update live gh token after baseline.
    fs::write(home_dir.join("notes.txt"), b"corrupted-note\n")?;
    fs::write(home_dir.join("extra.txt"), b"should-be-removed\n")?;
    let updated_gh_secret = b"github.com:\n  oauth_token: refreshed-after-baseline\n";
    fs::write(home_dir.join(".config/gh/hosts.yml"), updated_gh_secret)?;
    home_db.sync_bidirectional(&home_dir)?;

    // Restore baseline -> non-secret files revert, extra file removed, live credentials UNTOUCHED!
    store.restore(&baseline.manifest, "revert non-secret notes")?;
    ensure!(fs::read(home_dir.join("notes.txt"))? == b"baseline-note\n");
    ensure!(!home_dir.join("extra.txt").exists());
    ensure!(fs::read(home_dir.join("later-private"))? == b"live");
    ensure!(
        fs::read(home_dir.join(".config/gh/hosts.yml"))? == updated_gh_secret,
        "restore must never delete or overwrite live excluded gh credentials"
    );
    ensure!(
        fs::read(home_dir.join(".ssh/id_ed25519"))? == ssh_secret,
        "restore must never delete live excluded ssh credentials"
    );
    // home.sqlite3 reconciled cleanly: notes reverted, live gh token preserved.
    let db_notes = home_db.get("notes.txt")?.expect("restored notes in DB");
    let db_gh = home_db.get(".config/gh/hosts.yml")?.expect("live gh secret still in DB");
    ensure!(db_notes.content_blob.as_deref() == Some(b"baseline-note\n".as_slice()));
    ensure!(db_gh.content_blob.as_deref() == Some(updated_gh_secret.as_slice()));
    ensure!(home_db.get("extra.txt")?.is_none());

    fs::remove_dir_all(&data_dir).ok();
    Ok(())
}

#[test]
fn readonly_wasi_run_does_not_create_or_mutate_home_db() -> Result<()> {
    let data_dir = temp_data_dir("readonly-home")?;
    let home_dir = data_dir.join("home");
    fs::create_dir_all(home_dir.join(".config/gh"))?;
    fs::write(home_dir.join(".config/gh/hosts.yml"), b"readonly-check\n")?;

    let mut runtime = WasmRuntime::with_mounts(vec![MountSpec::new(
        home_dir,
        HOME_GUEST_PATH,
        MountMode::ReadOnly,
        true,
        false,
    )])?;
    let stdout = MemoryOutputPipe::new(4096);
    let outcome = runtime.run_wasi_module(
        READ_GH_HOSTS_WAT.as_bytes(),
        WasiCommand::new(std::io::empty(), stdout.clone(), std::io::empty()),
    )?;
    ensure!(outcome == WasiRunOutcome::Exited(0), "readonly run exited {outcome:?}");
    ensure!(stdout.contents().as_ref() == b"readonly-check\n");
    ensure!(
        !data_dir.join(HOME_DB_FILENAME).exists(),
        "read-only /home run must not create home.sqlite3"
    );

    fs::remove_dir_all(&data_dir).ok();
    Ok(())
}
