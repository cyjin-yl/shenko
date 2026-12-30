use super::*;
use rusqlite::Connection;
use shenko_types::installation::InstallationDomain;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Result<(Self, Node, Connection)> {
        let root = std::env::temp_dir().join(format!("shenko-renew-{}", EntityId::new()));
        std::fs::create_dir(&root)?;
        let fixture = Self(root);
        let path = fixture.0.join("node");
        let node = Node::open(&path)?;
        let other = Connection::open(path.join("node.sqlite3"))?;
        Ok((fixture, node, other))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

fn observation(conn: &Connection) -> rusqlite::Result<String> {
    conn.query_row("SELECT v FROM meta WHERE k='component_candidate'", [], |row| row.get(0))
}

async fn renew_after_retry(
    node: Node, observed: Instant, id: EntityId, reader: &Connection, release: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let before = observation(reader)?;
    let runtime = CancellationToken::new();
    let (attempt, mut started) = tokio::sync::mpsc::unbounded_channel();
    let heartbeat = spawn_heartbeat(node, observed, id, runtime.child_token(), runtime.clone(), move || {
        let _ = attempt.send(());
        None
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        // 第二次尝试证明第一次已在持锁期间返回，且确实经过退避。
        started.recv().await.context("first renewal missing")?;
        started.recv().await.context("retry missing")?;
        release()?;
        while observation(reader)? == before {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    }).await??;
    assert!(!runtime.is_cancelled());
    runtime.cancel();
    heartbeat.await??;
    Ok(())
}

#[tokio::test]
async fn renewal_retries_while_the_host_cannot_poll_timers() -> Result<()> {
    let (_fixture, mut node, writer) = Fixture::new()?;
    let id = EntityId::new();
    let at = node.advertise_component_runtime(id, None)?;
    writer.execute_batch("BEGIN IMMEDIATE")?;
    let runtime = CancellationToken::new();
    let (tx, rx) = std::sync::mpsc::channel();
    let heartbeat = spawn_heartbeat(node, at, id, runtime.child_token(), runtime.clone(), move || {
        let _ = tx.send(());
        None
    });
    // Keep the only host thread busy across a real busy timeout and backoff.
    let retry = (0..2).try_for_each(|_| rx.recv_timeout(Duration::from_secs(4)));
    writer.execute_batch("ROLLBACK")?;
    runtime.cancel();
    heartbeat.await??;
    retry.context("renewal waited for the host event loop")?;
    Ok(())
}

#[tokio::test]
async fn blocked_contention_warning_cannot_delay_renewal() -> Result<()> {
    use std::sync::{Mutex, mpsc};
    use tracing_subscriber::{Layer, layer::SubscriberExt};

    // Use the same process-wide subscriber as the host. Other tests also
    // exercise this callsite and must never share a blocking subscriber.
    const CHILD: &str = "SHENKO_TEST_BLOCKED_RENEWAL_LOG";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "node_sync::component_runtime::renewal_tests::blocked_contention_warning_cannot_delay_renewal", "--nocapture"])
            .env(CHILD, "1").status()?;
        ensure!(status.code() == Some(71), "blocked log helper did not complete: {status}");
        return Ok(());
    }

    struct SlowSink(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>);
    impl<S: tracing::Subscriber> Layer<S> for SlowSink {
        fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
            let meta = event.metadata();
            if *meta.level() == tracing::Level::WARN && meta.fields().field("since_renewal_ms").is_some() {
                let _ = self.0.send(());
                let _ = self.1.lock().unwrap().recv_timeout(Duration::from_secs(15));
            }
        }
    }

    let (fixture, mut node, reader) = Fixture::new()?;
    let id = EntityId::new();
    let at = node.advertise_component_runtime(id, None)?;
    let before = observation(&reader)?;
    let permit = InstallationDomain::open(&fixture.0)?.acquire()?;
    let runtime = CancellationToken::new();
    let (entered, warned) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let subscriber = tracing_subscriber::registry().with(SlowSink(entered, Mutex::new(blocked)));
    tracing::subscriber::set_global_default(subscriber)?;
    let heartbeat = spawn_heartbeat(node, at, id, runtime.child_token(), runtime.clone(), || None);
    let seen = warned.recv_timeout(Duration::from_secs(5));
    drop(permit);
    let progress = tokio::time::timeout(Duration::from_secs(5), async {
        while observation(&reader)? == before {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        ensure!(!runtime.is_cancelled());
        Ok::<_, anyhow::Error>(())
    }).await;
    let released = release.send(());
    runtime.cancel();
    heartbeat.await??;
    seen.context("missing contention warning")?;
    released.context("subscriber already returned")?;
    progress.context("renewal waited for the diagnostic sink")??;
    drop(reader);
    drop(fixture);
    std::process::exit(71)
}

#[tokio::test]
async fn short_writer_releases_and_original_heartbeat_renews() -> Result<()> {
    let (_fixture, mut node, writer) = Fixture::new()?;
    let id = EntityId::new();
    let observed = node.advertise_component_runtime(id, None)?;
    writer.execute_batch("BEGIN IMMEDIATE")?;
    renew_after_retry(node, observed, id, &writer, || {
        ensure!(observed.elapsed() >= Duration::from_secs(1));
        writer.execute_batch("ROLLBACK")?;
        Ok(())
    }).await
}

#[tokio::test]
async fn permit_released_with_less_than_one_second_left_can_still_renew() -> Result<()> {
    let (fixture, mut node, reader) = Fixture::new()?;
    let id = EntityId::new();
    node.advertise_component_runtime(id, None)?;
    let permit = InstallationDomain::open(&fixture.0)?.acquire()?;
    let deadline = Instant::now() + Duration::from_millis(900);
    renew_after_retry(node, deadline - COMPONENT_RENEWAL_WINDOW, id, &reader, || {
        drop(permit);
        Ok(())
    }).await
}

#[tokio::test]
async fn reader_blocks_commit_until_deadline_without_late_renewal() -> Result<()> {
    let (_fixture, mut node, reader) = Fixture::new()?;
    let id = EntityId::new();
    let observed = node.advertise_component_runtime(id, None)?;
    reader.execute_batch("BEGIN")?;
    let before = observation(&reader)?;
    let runtime = CancellationToken::new();
    let heartbeat = spawn_heartbeat(node, observed, id, runtime.child_token(), runtime.clone(), || None);
    tokio::time::timeout(COMPONENT_RENEWAL_WINDOW + Duration::from_secs(2), runtime.cancelled()).await?;
    let elapsed = observed.elapsed();
    assert!(elapsed >= COMPONENT_RENEWAL_WINDOW);
    assert!(elapsed < Duration::from_secs(shenko_node::COMPONENT_PRESENCE_FRESH_SECS as u64));
    reader.execute_batch("ROLLBACK")?;
    let failure = heartbeat.await?.expect_err("reader blocked commit");
    eprintln!("runtime stopped after {elapsed:?}: {failure:#}");
    assert_eq!(observation(&reader)?, before);
    Ok(())
}

#[tokio::test]
async fn permit_contention_cannot_extend_budget_or_revive_replaced_owner() -> Result<()> {
    let (fixture, mut node, reader) = Fixture::new()?;
    let id = EntityId::new();
    node.advertise_component_runtime(id, None)?;
    let permit = InstallationDomain::open(&fixture.0)?.acquire()?;
    let runtime = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_millis(500);
    let heartbeat = spawn_heartbeat(node, deadline - COMPONENT_RENEWAL_WINDOW, id,
        runtime.child_token(), runtime.clone(), || None);
    tokio::time::timeout(Duration::from_secs(2), runtime.cancelled()).await?;
    assert!(Instant::now() >= deadline);
    drop(permit);
    let failure = heartbeat.await?.expect_err("permit unavailable");
    assert!(shenko_node::node_contention(&failure), "{failure:#}");

    let mut original = Node::open(&fixture.0.join("node"))?;
    let observed = original.advertise_component_runtime(id, None)?;
    Node::open(&fixture.0.join("node"))?.advertise_component_runtime(EntityId::new(), None)?;
    let replacement = observation(&reader)?;
    let runtime = CancellationToken::new();
    let heartbeat = spawn_heartbeat(original, observed, id, runtime.child_token(), runtime.clone(), || None);
    let failure = tokio::time::timeout(Duration::from_secs(2), heartbeat).await??
        .expect_err("superseded runtime");
    assert!(failure.is::<ComponentUnavailable>() && runtime.is_cancelled(), "{failure:#}");
    assert_eq!(observation(&reader)?, replacement);
    Ok(())
}

#[test]
fn queued_permit_and_slow_commit_do_not_pay_the_wait_twice() -> Result<()> {
    let (fixture, mut node, _reader) = Fixture::new()?;
    let id = EntityId::new();
    let observed = node.advertise_component_runtime(id, None)?;
    let _permit = InstallationDomain::open(&fixture.0)?.acquire()?;
    let busy = node.refresh_component_runtime(id, None, observed + COMPONENT_RENEWAL_WINDOW, |_| ())
        .expect_err("the installation is held");
    assert!(busy.is::<shenko_node::NodeBusy>());
    let start = observed + Duration::from_secs(5);
    let queued = start + Duration::from_millis(250);
    assert!(renewal_wake(observed, start, queued, Some(&busy)) <= queued);
    assert_eq!(renewal_wake(observed, start, start, Some(&busy)), start + Duration::from_millis(100));
    assert_eq!(renewal_wake(observed, observed, observed + Duration::from_secs(3), None), start);
    let deadline = observed + COMPONENT_RENEWAL_WINDOW;
    let late = deadline - Duration::from_millis(25);
    assert_eq!(renewal_wake(observed, late, late, Some(&busy)), deadline);
    Ok(())
}

#[test]
fn permit_then_reader_contention_preserves_a_retry_before_expiry() -> Result<()> {
    let (fixture, mut node, reader) = Fixture::new()?;
    let id = EntityId::new();
    let observed = node.advertise_component_runtime(id, None)?;
    let deadline = observed + COMPONENT_RENEWAL_WINDOW;
    let permit = InstallationDomain::open(&fixture.0)?.acquire()?;
    let busy = node.refresh_component_runtime(id, None, deadline, |_| ())
        .expect_err("permit still held");
    assert!(busy.is::<shenko_node::NodeBusy>());
    drop(permit);

    reader.execute_batch("BEGIN")?;
    let before = observation(&reader)?;
    let committing = std::cell::Cell::new(false);
    let blocked = node.refresh_component_runtime(id, None, deadline, |phase| {
        if phase == "node.renew.commit" { committing.set(true); }
    }).expect_err("reader blocks commit");
    assert!(committing.get() && shenko_node::node_contention(&blocked));
    assert!(!blocked.is::<shenko_node::NodeBusy>());

    // Only the clock inputs are synthetic. Feed both actual errors through
    // the same schedule without a sub-second constraint on the test machine.
    let start = deadline - Duration::from_millis(1200);
    let attempt = renewal_wake(observed, start, start + Duration::from_millis(80), Some(&busy));
    let finished = attempt + Duration::from_millis(250);
    let wake = renewal_wake(observed, attempt, finished, Some(&blocked));
    assert!(wake > finished && wake < deadline);
    let early = observed + Duration::from_secs(5);
    assert_eq!(renewal_wake(observed, early, early, Some(&blocked)), early + Duration::from_secs(1));
    let late = deadline - Duration::from_millis(25);
    assert_eq!(renewal_wake(observed, late, late, Some(&blocked)), deadline);
    reader.execute_batch("ROLLBACK")?;
    assert_eq!(observation(&reader)?, before);
    node.refresh_component_runtime(id, None, deadline, |_| ())?;
    assert_ne!(observation(&reader)?, before);
    Ok(())
}

/// A reader holding a node.sqlite3 SHARED lock for longer than the old 250 ms
/// poll slice must not fail the renewal commit with `database is locked`: the
/// renewal waits for the bounded read within its window and commits.
#[test]
fn renewal_waits_for_a_long_reader_within_the_window() -> Result<()> {
    let (_fixture, mut node, reader) = Fixture::new()?;
    let id = EntityId::new();
    node.advertise_component_runtime(id, None)?;
    let before = observation(&reader)?;
    reader.busy_timeout(Duration::from_secs(5))?;
    let (holding_tx, holding_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || -> Result<Connection> {
        reader.execute_batch("BEGIN")?;
        let _: String = reader.query_row(
            "SELECT v FROM meta WHERE k='component_candidate'", [], |row| row.get(0))?;
        holding_tx.send(())?;
        std::thread::sleep(Duration::from_millis(1200));
        reader.execute_batch("COMMIT")?;
        Ok(reader)
    });
    holding_rx.recv_timeout(Duration::from_secs(5)).context("reader never held SHARED")?;
    let started = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(10);
    node.refresh_component_runtime(id, None, deadline, |_| ())?;
    let waited = started.elapsed();
    let reader = holder.join().map_err(|_| anyhow::anyhow!("reader panicked"))??;
    assert!(waited >= Duration::from_secs(1),
        "renewal must wait for the reader instead of failing after the 250 ms slice (waited {waited:?})");
    assert_ne!(observation(&reader)?, before);
    Ok(())
}

/// A reader that keeps taking short-lived SHARED locks back-to-back (the shape
/// of the authority probe's chunked node.sqlite3 reads) must not starve the
/// heartbeat: the renewal waits for the current bounded read, SQLite holds
/// PENDING while waiting so the reader cannot start the next read, and the
/// commit lands inside the renewal window.
#[tokio::test]
async fn heartbeat_renews_while_a_chunked_reader_keeps_node_locked() -> Result<()> {
    let (fixture, mut node, reader) = Fixture::new()?;
    let id = EntityId::new();
    let observed = node.advertise_component_runtime(id, None)?;
    let check = Connection::open(fixture.0.join("node").join("node.sqlite3"))?;
    check.busy_timeout(Duration::from_secs(5))?;
    let before = observation(&check)?;
    reader.busy_timeout(Duration::from_secs(5))?;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader_stop = std::sync::Arc::clone(&stop);
    // The first renewal runs immediately. Wait until a reader really holds SHARED.
    let (ready, held) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || -> Result<()> {
        let mut ready = Some(ready);
        while !reader_stop.load(std::sync::atomic::Ordering::Relaxed) {
            reader.execute_batch("BEGIN")?;
            let _: String = reader.query_row(
                "SELECT v FROM meta WHERE k='component_candidate'", [], |row| row.get(0))?;
            if let Some(ready) = ready.take() { ready.send(())?; }
            std::thread::sleep(Duration::from_millis(600));
            reader.execute_batch("COMMIT")?;
        }
        Ok(())
    });
    held.recv_timeout(Duration::from_secs(5)).context("reader never held SHARED")?;
    let runtime = CancellationToken::new();
    let heartbeat = spawn_heartbeat(node, observed, id, runtime.child_token(), runtime.clone(), || None);
    let renewed = tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if observation(&check)? != before { return Ok::<_, anyhow::Error>(()); }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await;
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let joined = holder.join().map_err(|_| anyhow::anyhow!("reader panicked"))?;
    runtime.cancel();
    heartbeat.await??;
    joined?;
    renewed.context("heartbeat did not renew while the chunked reader kept node.sqlite3 locked")??;
    Ok(())
}

/// The #788/#791 interaction through the real heartbeat: the first attempt
/// finds the installation permit busy (100 ms retry), the retry acquires the
/// permit but its commit meets a node.sqlite3 reader (SQLITE_BUSY, bounded
/// backoff), and the third attempt commits inside the 20s window without
/// cancelling the runtime.
#[tokio::test]
async fn permit_busy_then_sqlite_busy_still_renews_before_expiry() -> Result<()> {
    let (fixture, mut node, reader) = Fixture::new()?;
    let id = EntityId::new();
    let observed = node.advertise_component_runtime(id, None)?;
    let check = Connection::open(fixture.0.join("node").join("node.sqlite3"))?;
    check.busy_timeout(Duration::from_secs(5))?;
    let before = observation(&check)?;
    // Hold node.sqlite3 SHARED from the start so renewal commits meet
    // SQLITE_BUSY, and hold the installation permit so the first attempts
    // report NodeBusy before they ever reach a commit.
    reader.busy_timeout(Duration::from_secs(5))?;
    reader.execute_batch("BEGIN")?;
    let _: String = reader.query_row(
        "SELECT v FROM meta WHERE k='component_candidate'", [], |row| row.get(0))?;
    let permit = InstallationDomain::open(&fixture.0)?.acquire()?;
    let runtime = CancellationToken::new();
    let (attempt, mut started) = tokio::sync::mpsc::unbounded_channel();
    let heartbeat = spawn_heartbeat(node, observed, id, runtime.child_token(), runtime.clone(), move || {
        let _ = attempt.send(());
        None
    });
    // Attempt 1 finds the permit busy (NodeBusy) and is retried in 100 ms.
    started.recv().await.context("first renewal attempt missing")?;
    // Let attempt 1 pass its 250 ms permit wait and fail, then release the
    // permit so the next attempt acquires it and meets the SHARED reader.
    tokio::time::sleep(Duration::from_millis(400)).await;
    drop(permit);
    // A later attempt now acquires the permit, but its BEGIN IMMEDIATE commit
    // meets the SHARED reader: SQLITE_BUSY after the 2 s cap, then ~1 s backoff.
    let _ = tokio::time::timeout(Duration::from_secs(5), started.recv()).await
        .context("retry after permit busy missing")?;
    // Let that attempt's commit fail (2 s) and the backoff elapse, then free
    // the reader so the next attempt commits inside the renewal window.
    tokio::time::sleep(Duration::from_millis(3000)).await;
    reader.execute_batch("ROLLBACK")?;
    // The next attempt must commit inside the 20s renewal window.
    tokio::time::timeout(Duration::from_secs(10), async {
        while observation(&check)? == before {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, anyhow::Error>(())
    }).await.context("renewal did not commit inside the window")??;
    assert!(!runtime.is_cancelled(), "combined permit-busy and SQLITE_BUSY must not cancel the runtime");
    runtime.cancel();
    heartbeat.await??;
    Ok(())
}
