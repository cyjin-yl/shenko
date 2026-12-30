#![cfg(unix)]

use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use shenko_space::{
    Change::{Capture, Remove},
    Exclusions, Provenance, Space,
};

fn info() -> Provenance<'static> {
    Provenance {
        author: "fixture",
        unix_seconds: 1_800_000_000,
        reason: "test",
        run: "run-1",
    }
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let result = Command::new("git")
        .current_dir(root.join("memory-git"))
        .args(args)
        .output()?;
    ensure!(
        result.status.success(),
        "{args:?} {:?}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(String::from_utf8(result.stdout)?)
}

fn fixture() -> Result<(tempfile::TempDir, File, Space)> {
    let root = tempfile::tempdir()?;
    fs::create_dir(root.path().join("memory-git"))?;
    git(
        root.path(),
        &[
            "init",
            "--bare",
            "--object-format=sha1",
            "--initial-branch=main",
        ],
    )?;
    fs::create_dir_all(root.path().join("live/home"))?;
    let live = File::open(root.path().join("live"))?;
    let space = Space::open(root.path(), Exclusions::default())?;
    Ok((root, live, space))
}

#[test]
fn large_tree_shares_subtrees_and_chunks() -> Result<()> {
    let (dir, live, mut space) = fixture()?;
    let home = dir.path().join("live/home");
    let mut state = 17_u32;
    let mut bytes = vec![0; 5 * 1024 * 1024 + 1];
    for b in &mut bytes {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        *b = state as u8;
    }
    fs::create_dir(home.join("assets"))?;
    fs::write(home.join("assets/data"), &bytes)?;
    let mut paths = vec!["/home/assets/data".to_owned()];
    for i in 0..32 {
        fs::create_dir(home.join(i.to_string()))?;
        for j in 0..32 {
            fs::write(home.join(format!("{i}/{j}")), format!("{i} {j}"))?;
            paths.push(format!("/home/{i}/{j}"));
        }
    }
    let changes: Vec<_> = paths.iter().map(|s| Capture(s)).collect();
    let initial = space.commit(None, &live, &changes, info())?;
    let a = initial.appended.context("首次提交")?;
    assert!(initial.pack_bytes > 5 * 1024 * 1024);
    fs::write(home.join("1/2"), b"edit")?;
    let small = space.commit(Some(a), &live, &[Capture("/home/1/2")], info())?;
    let b = small.appended.context("小改动")?;
    assert!(small.pack_bytes < 8192);
    let db = Connection::open(dir.path().join("space/tail.db"))?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM locations", [], |r| r.get::<_, i64>(0))?,
        5
    );
    bytes[500] ^= 1;
    fs::write(home.join("assets/data"), &bytes)?;
    let delta = space.commit(Some(b), &live, &[Capture("/home/assets/data")], info())?;
    assert!(delta.pack_bytes < initial.pack_bytes / 3);
    // 损坏第一批的 blob，最新提交仍可读。修复后应能原样重试。
    let pack = fs::read_dir(dir.path().join("memory-git/objects/pack"))?
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .map(|e| e.path())
        .find(|p| {
            p.extension().is_some_and(|s| s == "pack")
                && p.metadata().is_ok_and(|m| m.len() > 5 * 1024 * 1024)
        })
        .context("找不到首次直写 pack")?;
    use std::os::unix::fs::{FileExt, PermissionsExt};
    fs::set_permissions(&pack, fs::Permissions::from_mode(0o600))?;
    let file = File::options().read(true).write(true).open(pack)?;
    let mut byte = [0];
    file.read_exact_at(&mut byte, 100)?;
    file.write_all_at(&[byte[0] ^ 1], 100)?;
    assert!(space.flush().is_err());
    assert!(!dir.path().join("memory-git/refs/heads/space").exists());
    file.write_all_at(&byte, 100)?;
    space.flush()?;
    let c = delta.appended.context("单块修改")?;
    let mut actual = Vec::new();
    space.snapshot(c)?.read("/home/assets/data", &mut actual)?;
    assert_eq!(actual.len(), bytes.len());
    assert!(actual == bytes);
    let subtree = |id| git(dir.path(), &["rev-parse", &format!("{id}:home/assets")]);
    assert_eq!(subtree(a)?, subtree(b)?);
    git(dir.path(), &["fsck", "--strict"])?;
    eprintln!(
        "pack bytes: initial={} small={} chunk={}",
        initial.pack_bytes, small.pack_bytes, delta.pack_bytes
    );
    Ok(())
}

#[test]
fn history_survives_deletion_restore_flush_and_reopen() -> Result<()> {
    let (dir, live, mut space) = fixture()?;
    let file = dir.path().join("live/home/note");
    fs::write(&file, b"first")?;
    let a = space
        .commit(None, &live, &[Capture("/home/note")], info())?
        .appended
        .context("首次提交")?;
    let same = space.commit(Some(a), &live, &[Capture("/home/note")], info())?;
    assert_eq!((same.appended, same.pack_bytes), (None, 0));
    let b = space
        .commit(Some(a), &live, &[Remove("/home/note")], info())?
        .appended
        .context("删除")?;
    assert!(
        space
            .snapshot(b)?
            .read("/home/note", &mut Vec::new())
            .is_err()
    );
    assert!(space.restore(a, a, info()).is_err());
    fs::write(&file, b"live")?;
    let c = space.restore(b, a, info())?.appended.context("恢复")?;
    drop(space);
    let mut space = Space::open(dir.path(), Exclusions::default())?;
    assert_eq!(space.head()?, Some(c));
    space.flush()?;
    space.flush()?;
    assert_eq!(
        git(dir.path(), &["rev-parse", "refs/heads/space"])?.trim(),
        c.to_string()
    );
    assert_eq!(
        git(dir.path(), &["symbolic-ref", "HEAD"])?.trim(),
        "refs/heads/main"
    );
    assert_eq!(git(dir.path(), &["show", "space:home/note"])?, "first");
    git(dir.path(), &["repack", "-ad"])?;
    let space = Space::open(dir.path(), Exclusions::default())?;
    let snapshot = space.snapshot(c)?;
    assert_eq!(snapshot.parent(), Some(b));
    assert_eq!(space.snapshot(b)?.parent(), Some(a));
    assert_eq!(snapshot.commit().tree, space.snapshot(a)?.commit().tree);
    let copy = snapshot.materialize()?;
    let path = copy.path().join("home/note");
    assert_eq!(fs::read(&path)?, b"first");
    assert!(path.metadata()?.permissions().readonly());
    assert!(copy.path().metadata()?.permissions().readonly());
    drop(copy);
    assert!(!path.exists());
    assert_eq!(fs::read(file)?, b"live");
    Ok(())
}

#[test]
fn excluded_paths_never_become_git_objects_or_follow_links() -> Result<()> {
    let (dir, live, space) = fixture()?;
    drop(space);
    let mut policy = Exclusions::default();
    policy.add("/home/hidden")?;
    let denied = [
        "/home/.config/gh/hosts.yml",
        "/home/.config/mail/auth",
        "/home/nested/.CoNfIg/MaIl/login",
        "/home/nested/.SSH/key",
        "/home/id_ed25519",
        "/home/id_rsa.bak",
        "/home/.ID_DSA.bak",
        "/home/id_ed25519_sk~",
        "/home/.clientSecret.json",
        "/home/nested/apiToken.txt",
        "/home/.env.local",
        "/home/.ToKeN",
        "/home/.password",
        "/home/db.SECRET.json",
        "/home/.local/share/keyrings/data",
        "/home/.docker/config.json",
        "/home/hidden/private",
    ];
    let live_dir = dir.path().join("live");
    for path in denied {
        assert!(policy.excludes(path)?);
        let file = live_dir.join(&path[1..]);
        fs::create_dir_all(file.parent().context("父目录")?)?;
        fs::write(file, b"excluded-fixture")?;
    }
    for path in [
        "/home/.config/gh-pages",
        "/home/hidden-copy",
        "/home/.notes",
        "/home/tokenizer.rs",
    ] {
        assert!(!policy.excludes(path)?);
    }
    let mut space = Space::open(dir.path(), policy)?;
    fs::write(live_dir.join("home/.notes"), b"visible")?;
    let mut changes: Vec<_> = denied.iter().map(|s| Capture(s)).collect();
    changes.push(Capture("/home/.notes"));
    let out = space.commit(None, &live, &changes, info())?;
    assert_eq!(out.excluded.len(), denied.len());
    let a = out.appended.context("公开文件")?;
    let home = live_dir.join("home");
    symlink(".config/gh", home.join("alias"))?;
    symlink(".config/gh/hosts.yml", home.join("indirect"))?;
    fs::hard_link(home.join("hidden/private"), home.join("second"))?;
    fs::write(
        home.join("renamed"),
        b"-----BEGIN OPENSSH PRIVATE KEY-----\nfixture",
    )?;
    for bad in [
        "/home/alias/hosts.yml",
        "/home/indirect",
        "/home/second",
        "/home/renamed",
        "/home/../other",
        "/home//note",
        "/.shenko/large/foo",
    ] {
        assert!(
            space
                .commit(Some(a), &live, &[Capture(bad)], info())
                .is_err(),
            "{bad}"
        );
    }
    assert_eq!(space.head()?, Some(a));
    space.flush()?;
    let message = git(dir.path(), &["log", "-1", "--format=%B", "space"])?;
    for path in denied {
        assert!(message.contains(&format!("Excluded: {path}")));
    }
    let objects = git(
        dir.path(),
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objecttype)",
        ],
    )?;
    assert_eq!(objects.lines().filter(|kind| *kind == "blob").count(), 1);
    assert_eq!(git(dir.path(), &["show", "space:home/.notes"])?, "visible");
    assert!(!message.contains("excluded-fixture"));
    assert_eq!(fs::read(home.join("hidden/private"))?, b"excluded-fixture");
    Ok(())
}

#[test]
fn aborted_head_move_and_corrupt_tail_do_not_publish() -> Result<()> {
    let (dir, live, mut space) = fixture()?;
    let file = dir.path().join("live/home/note");
    fs::write(&file, b"prior")?;
    let a = space
        .commit(None, &live, &[Capture("/home/note")], info())?
        .appended
        .context("起点")?;
    space.flush()?;
    let db = Connection::open(dir.path().join("space/tail.db"))?;
    db.execute_batch("CREATE TRIGGER interrupt BEFORE INSERT ON heads BEGIN SELECT RAISE(ABORT,'interrupt'); END;")?;
    fs::write(file, b"new")?;
    assert!(
        space
            .commit(Some(a), &live, &[Capture("/home/note")], info())
            .is_err()
    );
    drop(space);
    let mut space = Space::open(dir.path(), Exclusions::default())?;
    assert_eq!(space.head()?, Some(a));
    assert_eq!(
        db.query_row("SELECT count(*) FROM tail", [], |r| r.get::<_, i64>(0))?,
        0
    );
    db.execute_batch("DROP TRIGGER interrupt")?;
    let b = space
        .commit(Some(a), &live, &[Capture("/home/note")], info())?
        .appended
        .context("重试")?;
    db.execute_batch("UPDATE tail SET pack=substr(pack,1,length(pack)-1)")?;
    assert!(space.snapshot(b).is_err());
    assert!(space.flush().is_err());
    assert_eq!(
        git(dir.path(), &["rev-parse", "space"])?.trim(),
        a.to_string()
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM tail", [], |r| r.get::<_, i64>(0))?,
        1
    );
    Ok(())
}

#[test]
fn expanded_policy_prunes_inherited_and_restored_paths() -> Result<()> {
    let (dir, live, mut space) = fixture()?;
    let home = dir.path().join("live/home");
    fs::create_dir(home.join("local"))?;
    fs::write(home.join("local/item"), b"original")?;
    let a = space
        .commit(None, &live, &[Capture("/home/local/item")], info())?
        .appended
        .context("首次提交")?;
    drop(space);
    let mut policy = Exclusions::default();
    policy.add("/home/local/item")?;
    policy.add("/home/local")?;
    policy.add("/home/local/item")?;
    let mut space = Space::open(dir.path(), policy)?;
    let b = space
        .commit(Some(a), &live, &[], info())?
        .appended
        .context("移除已排除目录")?;
    assert_eq!(space.restore(b, a, info())?.appended, None);
    assert!(
        !space
            .snapshot(a)?
            .materialize()?
            .path()
            .join("home/local")
            .exists()
    );
    space.flush()?;
    assert!(git(dir.path(), &["ls-tree", "-r", "space"])?.is_empty());
    assert_eq!(fs::read(home.join("local/item"))?, b"original");
    Ok(())
}
