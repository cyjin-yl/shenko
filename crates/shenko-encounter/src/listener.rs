//! The resident LAN listener plugin (decision 0008 §4).
//!
//! [`LanListener`] is a Cordis plugin that owns one blocking worker through
//! the kernel's `ContextPreparation`. The worker hears signed cards on the
//! encounter group, keeps the episode policy ([`Presence`]) and hands every
//! new episode to an injected [`EncounterSink`]. Generation teardown and
//! kernel stop cancel the worker and join it, so nothing is recorded after
//! uninstall returns.
//!
//! This crate never touches the Store: the assembly's sink decides where an
//! encounter becomes durable and where health is recorded.

use crate::channel::{EncounterChannel, EnvelopeError, ledger_raw};
use crate::lan::{LanBeacon, Received};
use crate::presence::{Presence, PresenceBounds, Sighting};
use serde_json::Value;
use shenko_kernel::preparation::{ContextPreparation, PreparationCancellation};
use shenko_types::channel::ChannelEnvelope;
use std::borrow::Cow;
use std::fmt;
use std::io;
use std::sync::Arc;
use std::time::Duration;

/// Where the listener delivers what it heard.
pub trait EncounterSink: Send + Sync + 'static {
    /// Durably record one new encounter episode. An error stops the listener.
    fn record(&self, envelope: &ChannelEnvelope, raw: &Value) -> Result<(), String>;
    /// Report a health transition.
    fn health(&self, health: ListenerHealth);
}

/// The listener's health transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenerHealth {
    Listening {
        port: u16,
    },
    /// Sightings were dropped because the new-episode budget was spent.
    /// Counts are totals since this listener started.
    Degraded {
        over_budget: u64,
        rejected: u64,
    },
    /// The worker stopped and will not retry in place.
    Unavailable {
        error: String,
    },
}

/// Everything one listener generation needs.
pub struct LanListenerConfig {
    pub beacon: Arc<LanBeacon>,
    pub port: u16,
    pub channel: Arc<EncounterChannel>,
    pub sink: Arc<dyn EncounterSink>,
    pub bounds: PresenceBounds,
    /// How long one receive waits before the worker checks for cancellation.
    pub poll: Duration,
}

/// Why the listener worker stopped.
#[derive(Debug)]
pub enum ListenerError {
    Receive(io::Error),
    Envelope(EnvelopeError),
    Record(String),
}

impl fmt::Display for ListenerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Receive(error) => write!(f, "encounter LAN receive failed: {error}"),
            Self::Envelope(error) => write!(f, "{error}"),
            Self::Record(error) => write!(f, "recording an encounter failed: {error}"),
        }
    }
}

impl std::error::Error for ListenerError {}

/// The resident LAN listener plugin.
pub struct LanListener;

impl cordis_core::Plugin for LanListener {
    type Config = Arc<LanListenerConfig>;
    type Input = Self::Config;
    type PrepareError = std::convert::Infallible;
    type ApplyError = io::Error;

    fn name(&self) -> Cow<'_, str> {
        "encounter-lan-listener".into()
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: cordis_core::Context, config: &Self::Input) -> io::Result<()> {
        // Attach and reserve before capturing anything: generation teardown
        // and kernel pre-stop both join this one worker.
        let owner = ContextPreparation::<()>::attach(&ctx)
            .await
            .map_err(io::Error::other)?;
        let permit = owner.reserve_start().map_err(io::Error::other)?;
        let config = Arc::clone(config);
        permit
            .start(move |cancel| {
                // A stop is a reported health state (`unavailable`), not a
                // failed native work: returning the error would make every
                // later uninstall and kernel stop fail for an optional,
                // receive-only channel.
                if let Err(error) = listen(&config, &cancel) {
                    tracing::error!(owner = %cancel.owner_id(), %error, "encounter LAN listener stopped");
                }
                Ok(())
            })
            .map_err(io::Error::other)
    }
}

/// The over-budget state reported to the sink, at most once per window.
struct Budget {
    window_secs: i64,
    over_budget: u64,
    rejected: u64,
    /// When `Degraded` was last reported; `None` while healthy.
    reported_at: Option<i64>,
    last_over_budget: i64,
}

impl Budget {
    fn over(&mut self, now: i64, sink: &dyn EncounterSink) {
        self.over_budget += 1;
        self.last_over_budget = now;
        if self
            .reported_at
            .is_none_or(|reported| now - reported >= self.window_secs)
        {
            self.reported_at = Some(now);
            sink.health(ListenerHealth::Degraded {
                over_budget: self.over_budget,
                rejected: self.rejected,
            });
        }
    }

    fn settle(&mut self, now: i64, port: u16, sink: &dyn EncounterSink) {
        if self.reported_at.is_some() && now - self.last_over_budget >= self.window_secs {
            self.reported_at = None;
            sink.health(ListenerHealth::Listening { port });
        }
    }
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

fn listen(
    config: &LanListenerConfig,
    cancel: &PreparationCancellation,
) -> Result<(), ListenerError> {
    let sink = config.sink.as_ref();
    sink.health(ListenerHealth::Listening { port: config.port });
    let mut presence = Presence::new(config.bounds);
    let mut budget = Budget {
        window_secs: config.bounds.window_secs,
        over_budget: 0,
        rejected: 0,
        reported_at: None,
        last_over_budget: 0,
    };
    let stopped = |error: ListenerError| {
        sink.health(ListenerHealth::Unavailable {
            error: error.to_string(),
        });
        error
    };
    while !cancel.is_cancelled() {
        let received = config
            .beacon
            .receive(config.poll, now_secs)
            .map_err(|error| stopped(ListenerError::Receive(error)))?;
        match received {
            None => {}
            Some(Received::Encounter(encounter)) => match presence.observe(&encounter) {
                Sighting::NewEpisode => {
                    let envelope = config
                        .channel
                        .envelope(&encounter)
                        .map_err(|error| stopped(ListenerError::Envelope(error)))?;
                    sink.record(&envelope, &ledger_raw(&encounter))
                        .map_err(|error| stopped(ListenerError::Record(error)))?;
                }
                Sighting::Continuing => {}
                Sighting::OverBudget => budget.over(encounter.observed_at, sink),
            },
            Some(Received::Own) => tracing::debug!("encounter LAN: own beacon looped back"),
            Some(Received::Rejected { source, error }) => {
                budget.rejected += 1;
                tracing::debug!(%source, %error, "encounter LAN: rejected datagram");
            }
        }
        budget.settle(now_secs(), config.port, sink);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::{LanListening, account_scope};
    use crate::lan::{LAN_GROUP, LAN_PORT};
    use crate::test_support::{key, signed};
    use std::collections::BTreeSet;
    use std::net::UdpSocket;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recording {
        records: Mutex<Vec<(ChannelEnvelope, Value)>>,
        health: Mutex<Vec<ListenerHealth>>,
        /// Refuse every write, as a full disk would.
        refuse: bool,
    }

    impl EncounterSink for Recording {
        fn record(&self, envelope: &ChannelEnvelope, raw: &Value) -> Result<(), String> {
            if self.refuse {
                return Err("disk full".into());
            }
            self.records
                .lock()
                .unwrap()
                .push((envelope.clone(), raw.clone()));
            Ok(())
        }
        fn health(&self, health: ListenerHealth) {
            self.health.lock().unwrap().push(health);
        }
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    // Real Cordis lifecycle and real multicast on the loopback link.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lan_listener_records_one_episode_per_peer_and_joins_on_uninstall() {
        // Disjoint from the product port and from the lan.rs test range.
        let port = 49_200 + (std::process::id() % 1000) as u16;
        assert_ne!(port, LAN_PORT);
        let (own, a, sentinel) = (key("listener-own"), key("listener-a"), key("listener-b"));
        let beacon = LanBeacon::bind(BTreeSet::from([own.identity().clone()]), port).unwrap();
        let sink = Arc::new(Recording::default());
        let channel = Arc::new(EncounterChannel::new(
            account_scope("agent-1"),
            LanListening::Listening { port },
        ));
        let supervisor = shenko_kernel::Supervisor::new(shenko_types::ids::RuntimeGeneration(
            "encounter-listener-test".into(),
        ));
        supervisor.publish_services().await.unwrap();
        let config = LanListenerConfig {
            beacon: Arc::new(beacon),
            port,
            channel: channel.clone(),
            sink: sink.clone(),
            bounds: PresenceBounds::default(),
            poll: Duration::from_millis(250),
        };
        let handle = supervisor
            .spawn(LanListener, Arc::new(config))
            .await
            .unwrap();
        until("listening", || !sink.health.lock().unwrap().is_empty()).await;

        let announcer = UdpSocket::bind("0.0.0.0:0").unwrap();
        announcer.set_multicast_loop_v4(true).unwrap();
        announcer.set_multicast_ttl_v4(1).unwrap();
        let send = |bytes: &[u8]| {
            announcer.send_to(bytes, (LAN_GROUP, port)).unwrap();
        };
        let now = chrono::Utc::now().timestamp();
        let first = signed(&a, "Mika", "1", now).to_bytes().unwrap();
        send(&first);
        send(&signed(&a, "Mika", "2", now).to_bytes().unwrap());
        send(&signed(&a, "Mika", "3", now).to_bytes().unwrap());
        let mut tampered = signed(&a, "Mika", "4", now);
        tampered.card = tampered.card.replace("Mika", "Mikb");
        send(&tampered.to_bytes().unwrap());
        send(b"not a card");
        send(&signed(&own, "Me", "1", now).to_bytes().unwrap());
        // One socket queue in order: once the sentinel is recorded, every
        // datagram above has been processed.
        send(&signed(&sentinel, "B", "1", now).to_bytes().unwrap());
        let sentinel_id = sentinel.identity().to_string();
        until("the sentinel record", || {
            sink.records
                .lock()
                .unwrap()
                .iter()
                .any(|(e, _)| e.actor.platform_id == sentinel_id)
        })
        .await;

        let records = sink.records.lock().unwrap().clone();
        let peer = a.identity().to_string();
        let of_a: Vec<_> = records
            .iter()
            .filter(|(e, _)| e.actor.platform_id == peer)
            .collect();
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(of_a.len(), 1, "{records:?}");
        let (envelope, raw) = of_a[0];
        assert!(envelope.message_id.starts_with(&format!("{peer}/")));
        assert_eq!(
            raw["datagram"].as_str().unwrap().as_bytes(),
            first.as_slice()
        );
        assert_eq!(raw["transport"], "lan.multicast");

        // Uninstall cancels and joins the worker within its poll interval.
        tokio::time::timeout(Duration::from_secs(2), supervisor.uninstall(&handle))
            .await
            .expect("uninstall joined the worker")
            .unwrap();
        send(&signed(&a, "Mika renamed", "5", now).to_bytes().unwrap());
        tokio::time::sleep(Duration::from_millis(750)).await;
        assert_eq!(sink.records.lock().unwrap().len(), 2);
        assert_eq!(
            *sink.health.lock().unwrap(),
            vec![ListenerHealth::Listening { port }]
        );

        // A worker that stopped on its own has reported `unavailable`; that
        // must not turn uninstall or kernel stop into a lifecycle failure.
        let refusing = Arc::new(Recording {
            refuse: true,
            ..Recording::default()
        });
        let stopped = supervisor
            .spawn(
                LanListener,
                Arc::new(LanListenerConfig {
                    beacon: Arc::new(LanBeacon::bind(BTreeSet::new(), port).unwrap()),
                    port,
                    channel,
                    sink: refusing.clone(),
                    bounds: PresenceBounds::default(),
                    poll: Duration::from_millis(250),
                }),
            )
            .await
            .unwrap();
        until("listening", || !refusing.health.lock().unwrap().is_empty()).await;
        send(&signed(&a, "Mika", "6", now).to_bytes().unwrap());
        until("unavailable", || refusing.health.lock().unwrap().len() == 2).await;
        assert!(matches!(
            refusing.health.lock().unwrap()[1],
            ListenerHealth::Unavailable { .. }
        ));
        supervisor.uninstall(&stopped).await.unwrap();
        supervisor.stop().await.unwrap();
    }
}
