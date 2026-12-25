//! One owned blocking writer per runtime. The host outlives every incarnation.
use std::{path::PathBuf, sync::Arc, thread, time::{Duration, Instant}};

use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use shenko_store::Store;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::runtime_host::HostStop;

#[derive(Default)]
pub(crate) struct ReplicationPass {
    pub(super) cancel: CancellationToken,
    pub(super) budget: Option<Duration>,
    pub(super) effect: Mutex<()>,
}

impl ReplicationPass {
    pub(crate) fn check(&self) -> Result<()> {
        ensure!(!self.cancel.is_cancelled(), "replication cancelled; remote outcome unconfirmed");
        Ok(())
    }

    /// The runtime loop bounds every closure traversal; an on-demand
    /// `sync push` keeps the unbounded one.
    pub(super) fn is_runtime_tick(&self) -> bool {
        self.budget.is_some()
    }

    // Check under the same lock retirement probes *after* cancellation. Either
    // an effect is already in flight and replacement must fail closed, or the
    // reader can finish but can never publish its result or acknowledge a peer.
    pub(super) fn effect<T>(&self, write: impl FnOnce() -> Result<T>) -> Result<T> {
        let _active = self.effect.lock();
        self.check()?;
        write()
    }
}

pub(crate) struct ReplicationWorker {
    pass: Arc<ReplicationPass>,
    host: HostStop,
    thread: Option<thread::JoinHandle<()>>,
    finished: oneshot::Receiver<()>,
}

impl ReplicationWorker {
    pub(crate) fn start(
        cancel: &CancellationToken, host: &HostStop,
        run: impl FnOnce(&ReplicationPass) + Send + 'static,
    ) -> Self {
        let pass = Arc::new(ReplicationPass {
            cancel: cancel.child_token(), budget: Some(super::closure_budget()), ..Default::default()
        });
        let worker_pass = Arc::clone(&pass);
        let (done, finished) = oneshot::channel();
        let thread = thread::spawn(move || {
            run(&worker_pass);
            let _ = done.send(());
        });
        Self { pass, host: host.clone(), thread: Some(thread), finished }
    }

    pub(crate) async fn stop(self) -> Result<()> {
        let seconds = std::env::var("SHENKO_REPLICATION_STOP_SECS").ok()
            .and_then(|raw| raw.parse::<u64>().ok()).filter(|secs| *secs > 0).unwrap_or(60);
        self.stop_within(Duration::from_secs(seconds)).await
    }

    async fn stop_within(mut self, budget: Duration) -> Result<()> {
        self.pass.cancel.cancel();
        self.thread.as_ref().context("replication writer already joined")?.thread().unpark();
        if tokio::time::timeout(budget, &mut self.finished).await.is_err() {
            // Drop transfers the actual handle, even when this future itself
            // was aborted. Never report a successful join on timeout.
            anyhow::bail!("replication stop exceeded {budget:?}; writer retained by host");
        }
        self.thread.take().context("replication writer already joined")?
            .join().map_err(|_| anyhow::anyhow!("replication writer panicked"))?;
        tracing::info!(?budget, "replication writer joined");
        Ok(())
    }
}

impl Drop for ReplicationWorker {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.pass.cancel.cancel();
            thread.thread().unpark();
            let writing = self.pass.effect.try_lock().is_none();
            tracing::warn!(writing, "replication cancelled; host retains writer until joined");
            self.host.retain_replication(thread, writing);
        }
    }
}

/// Bring the Node's digest index into the page cache between passes, once per
/// runtime. It rests twice as long as it reads, so a slow disk stays free.
fn read_digest_index(
    data_dir: &std::path::Path, mut after: Option<String>, pass: &ReplicationPass, until: Instant,
) -> Result<Option<String>> {
    let node = shenko_node::Node::open(&data_dir.join("node"))?;
    while let Some(from) = &after {
        if pass.cancel.is_cancelled() || Instant::now() >= until { return Ok(after); }
        let started = Instant::now();
        after = node.read_digest_index(from)?;
        thread::park_timeout(started.elapsed() * 2);
    }
    tracing::info!("Node digest index read once");
    Ok(None)
}

pub(crate) fn spawn_runtime(
    store: Arc<Store>, data_dir: PathBuf, cancel: &CancellationToken, host: &HostStop,
) -> ReplicationWorker {
    ReplicationWorker::start(cancel, host, move |pass| {
        let mut index = Some(String::new());
        while !pass.cancel.is_cancelled() {
            let started = Instant::now();
            let pushed = {
                let _phase = shenko_store::timing::Phase::new("replication.pass");
                super::push_all(&data_dir, &store, pass)
            };
            if pass.cancel.is_cancelled() { break; }
            match pushed {
                Ok(status) => {
                    if status["peers"].as_array().is_some_and(|peers| {
                        peers.iter().any(|peer| peer["outcome"] == "unconfirmed")
                    }) {
                        tracing::warn!(%status, "replication debt retained; offline subject remains available");
                    }
                }
                Err(error) => tracing::error!(%error, "replication snapshot unavailable; no recoverability claim"),
            }
            let pause = super::replication_pause(started.elapsed());
            let idle = Instant::now();
            if index.is_some() {
                index = read_digest_index(&data_dir, index, pass, idle + pause).unwrap_or_else(|error| {
                    tracing::warn!(%error, "the Node digest index stays cold; admissions read it from disk");
                    None
                });
            }
            while !pass.cancel.is_cancelled() && idle.elapsed() < pause {
                thread::park_timeout(pause.saturating_sub(idle.elapsed()));
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{node_sync, runtime_host::RuntimeHost};
    use shenko_types::ids::EntityId;

    #[test]
    fn flushed_export_survives_cancellation_before_bookkeeping() -> Result<()> {
        use std::io::{self, Write};

        // write_transfer owns this writer until its final flush succeeds.
        // Cancel at return, after both archive and framing have been flushed.
        struct CancelAfterFlush<'a> {
            bytes: &'a mut Vec<u8>,
            cancel: &'a CancellationToken,
            flushed: bool,
        }
        impl Write for CancelAfterFlush<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.flushed = false;
                self.bytes.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.bytes.flush()?;
                self.flushed = true;
                Ok(())
            }
        }
        impl Drop for CancelAfterFlush<'_> {
            fn drop(&mut self) {
                if self.flushed {
                    self.cancel.cancel();
                }
            }
        }

        let dir = std::env::temp_dir().join(format!("shenko-flushed-{}", EntityId::new()));
        std::fs::create_dir(&dir)?;
        let open = || Store::open(dir.join("shenko.db"), dir.join("cas"));
        let store = open()?;
        let options = node_sync::cognition_report_options(&dir);
        let (header, _) = node_sync::header(&mut node_sync::open_node(&dir, &store)?)?;
        let export = store.export_cognition(&options)?;
        let peer = EntityId::new();
        let pass = ReplicationPass::default();
        let mut bytes = Vec::new();
        let writer = CancelAfterFlush {
            bytes: &mut bytes,
            cancel: &pass.cancel,
            flushed: false,
        };
        let sent = pass.effect(|| {
            node_sync::write_peer_transfer(writer, &header, &export, &store, peer, &pass)
        });
        assert!(pass.cancel.is_cancelled() && !bytes.is_empty());
        let mut next = Vec::new();
        assert!(
            node_sync::write_peer_transfer(&mut next, &header, &export, &store, peer, &pass).is_err()
        );
        assert!(next.is_empty());
        drop(store);
        let states = open()?.cognition_peer_statuses(&options)?;
        let state = states
            .iter()
            .find(|state| state.peer_id == peer)
            .context("flushed transfer missing after cancellation and reopen")?;
        let receipt = sent?;
        assert_eq!(state.exported_fingerprint.as_ref(), Some(&receipt.fingerprint));
        assert_eq!(state.exported_high_water, Some(receipt.high_water));
        assert!(state.unverified_transfer && !state.verified_recoverable);
        assert!(state.acked_fingerprint.is_none() && state.acked_high_water.is_none());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    /// Only a peer reads the report, and producing it re-reads the whole object
    /// closure. A tick without a peer must leave it alone; the first tick after
    /// an enrollment observes the Store again, whether or not the peer answers.
    #[test]
    fn runtime_tick_observes_the_store_only_for_an_enrolled_peer() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-peerless-{}", EntityId::new()));
        std::fs::create_dir(&dir)?;
        let store = Store::open(dir.join("shenko.db"), dir.join("cas"))?;
        let mut node = node_sync::open_node(&dir, &store)?;
        let tick = ReplicationPass { budget: Some(Duration::from_secs(60)), ..Default::default() };

        let status = node_sync::push_all(&dir, &store, &tick)?;
        assert_eq!(status["no_peers_unprotected"], true);
        assert!(node.cognition_report()?.is_none());

        let peer = EntityId::new();
        node.register_sync_peer(&shenko_node::SyncPeer {
            node_id: peer, ssh_target: "127.0.0.1".into(), remote_binary: "/nonexistent/shenko".into(),
            remote_data_dir: dir.join("peer"), workspaces: Vec::new(), remote_workspace_root: None,
        })?;
        let status = node_sync::push_all(&dir, &store, &tick)?;
        assert_eq!(status["no_peers_unprotected"], false);
        assert_eq!(status["peers"][0]["outcome"], "unconfirmed");
        assert!(node.cognition_report()?.is_some());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn late_reader_cannot_publish_or_record_export_after_replacement() -> Result<()> {
        let mut host = RuntimeHost::new(false)?;
        let dir = std::env::temp_dir().join(format!("shenko-retirement-{}", EntityId::new()));
        std::fs::create_dir(&dir)?;
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
        let node = node_sync::open_node(&dir, &store)?;
        let options = node_sync::cognition_report_options(&dir);
        let old = node_sync::cognition_observation(&store, &dir, None)?;
        let old_receipt = store.export_cognition(&options)?.write_archive(std::io::sink())?;
        let peer = EntityId::new();
        let ack = shenko_store::cognition::CognitionAck {
            peer_id: peer, fingerprint: old_receipt.fingerprint.clone(), high_water: old_receipt.high_water,
            verified: true, missing: Vec::new(), note: None,
        };
        let old_store = store.clone();
        let old_dir = dir.clone();
        let (ready, started) = oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let worker = ReplicationWorker::start(&CancellationToken::new(), &host.stop, move |pass| {
            let mut old_node = node_sync::open_node(&old_dir, &old_store).unwrap();
            ready.send(()).unwrap();
            paused.recv().unwrap();
            assert!(pass.effect(|| old_node.publish_cognition_report(&old)).is_err());
            assert!(pass.effect(|| old_store.note_cognition_export(peer, &old_receipt)).is_err());
            assert!(pass.effect(|| old_store.record_cognition_ack(&ack)).is_err());
        });
        started.await?;
        assert!(worker.stop_within(Duration::ZERO).await.is_err());
        assert!(!host.stop.is_stopping());
        assert!(node.cognition_report()?.is_none());
        let status = node_sync::push_all(&dir, &store, &ReplicationPass::default())?;
        let current = node.cognition_report()?.unwrap();
        assert_eq!(status["cognition_report"], serde_json::to_value(&current)?);
        resume.send(())?;
        host.finish(Ok(()))?;
        assert_eq!(node.cognition_report()?, Some(current));
        assert!(store.cognition_peer_statuses(&options)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn dropped_owner_fences_replacement_during_an_admitted_effect() -> Result<()> {
        let mut host = RuntimeHost::new(false)?;
        let (entered, active) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let worker = ReplicationWorker::start(&CancellationToken::new(), &host.stop, move |pass| {
            pass.effect(|| {
                entered.send(()).unwrap();
                held.recv()?;
                ensure!(pass.cancel.is_cancelled(), "owner left a live generation");
                Ok(())
            }).unwrap();
        });
        active.await?;
        drop(worker);
        assert!(host.stop.start_if_running(|| ()).is_none());
        release.send(())?;
        let error = host.finish(Ok(())).unwrap_err();
        assert!(error.root_cause().to_string().contains("replacement refused"), "{error:#}");
        Ok(())
    }
}
