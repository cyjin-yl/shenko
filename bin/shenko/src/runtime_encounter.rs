//! The receive-only `encounter` channel (decision 0008 §4): its node-local
//! ingress ledger, the resident LAN listener plugin and its health facts.
//!
//! The plugin crate maps verified cards into the channel boundary; this
//! assembly decides where they become durable. A heard card is written to the
//! plugin's own ingress ledger and reaches the subject through the same
//! S1-gated delivery as every adapter ledger. Listening sends no card (the
//! host's IGMP membership reports for the group are its only traffic) and
//! needs no key of this subject's own.
use std::{collections::BTreeSet, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use shenko_channel_adapters::SharedAdapterIngress;
use shenko_encounter::channel::{ENCOUNTER_CHANNEL_ID, ENCOUNTER_SOURCE, account_scope};
use shenko_encounter::{
    EncounterChannel, EncounterSink, LAN_GROUP, LAN_TRANSPORT, LanBeacon, LanListener,
    LanListenerConfig, LanListening, ListenerHealth, PresenceBounds,
};

use crate::runtime_adapters::spawn_ledger_delivery;
use crate::runtime_channels::journal_channel_error;

/// How long one LAN receive waits before the worker checks for cancellation.
const LISTENER_POLL: Duration = Duration::from_millis(250);
const JOURNAL_SOURCE: &str = "shenko::encounter";

pub(super) struct EncounterInstall<'a> {
    pub(super) supervisor: &'a shenko_kernel::Supervisor,
    pub(super) store: &'a Arc<shenko_store::Store>,
    pub(super) data_dir: &'a Path,
    pub(super) agent_id: shenko_types::ids::EntityId,
    pub(super) subject_inbox: &'a Arc<shenko_subject::inbox::Inbox>,
    pub(super) registry: &'a mut shenko_types::channel::ChannelRegistry,
    pub(super) consumer_cancel: &'a tokio_util::sync::CancellationToken,
    /// The LAN multicast port to listen on, or `None` when the operator
    /// turned listening off.
    pub(super) lan_port: Option<u16>,
}

/// Register the channel and start what can run.
///
/// The channel is always registered and its ledger always drained, so
/// recorded encounters still stage and show even when listening is off. A
/// ledger or socket that cannot be opened is recorded as `unavailable` and
/// journaled; the runtime keeps running without the listener.
pub(super) async fn install(input: EncounterInstall<'_>) -> Result<Option<cordis_core::FiberHandle>> {
    let EncounterInstall {
        supervisor, store, data_dir, agent_id, subject_inbox, registry, consumer_cancel, lan_port,
    } = input;
    let account = account_scope(&agent_id.to_string());
    let ledger = shenko_channel_adapters::open_ledger(data_dir, ENCOUNTER_CHANNEL_ID, &account);
    // Bind before registering, so the capability notes state what really
    // happened. An empty own set: this subject holds no encounter key yet.
    let beacon = match (&ledger, lan_port) {
        (_, None) => Ok(None),
        (Err(error), Some(_)) => Err(format!("the encounter ingress ledger is unavailable: {error}")),
        (Ok(_), Some(port)) => LanBeacon::bind(BTreeSet::new(), port)
            .map(|beacon| Some((port, Arc::new(beacon))))
            .map_err(|error| format!("joining {LAN_GROUP}:{port} failed: {error}")),
    };
    let listening = match &beacon {
        Ok(None) => LanListening::Off,
        Ok(Some((port, _))) => LanListening::Listening { port: *port },
        Err(error) => LanListening::Unavailable { error: error.clone() },
    };
    let channel = Arc::new(EncounterChannel::new(account.clone(), listening.clone()));
    registry.register(channel.clone()).context("register encounter channel plugin")?;
    let (state, error) = match &listening {
        LanListening::Listening { .. } => ("listening", None),
        LanListening::Off => ("off", None),
        LanListening::Unavailable { error } => ("unavailable", Some(error.clone())),
    };
    record_health(store, &account, state, health_detail(lan_port, error.as_deref(), None))?;
    if let Some(error) = error {
        tracing::warn!(%error, "encounter LAN listening is unavailable; the runtime continues without it");
        journal_channel_error(
            store, agent_id, "encounter_lan_unavailable", JOURNAL_SOURCE, error,
            serde_json::json!({ "port": lan_port }),
        );
    }
    let ledger = match ledger {
        Ok(ledger) => ledger,
        Err(error) => {
            // With listening on, the error above already names this failure.
            if lan_port.is_none() {
                tracing::warn!(%error, "the encounter ingress ledger is unavailable; recorded encounters stay undelivered");
                journal_channel_error(
                    store, agent_id, "encounter_ledger_unavailable", JOURNAL_SOURCE, error,
                    serde_json::json!({}),
                );
            }
            return Ok(None);
        }
    };
    spawn_ledger_delivery(
        Arc::clone(&ledger), registry.clone(), store, agent_id,
        subject_inbox.sender(), consumer_cancel.clone(),
    );
    let Ok(Some((port, beacon))) = beacon else {
        return Ok(None);
    };
    let sink = Arc::new(LedgerSink {
        ledger,
        store: Arc::clone(store),
        agent_id,
        account,
        port,
        // The startup fact above already names this state.
        last: parking_lot::Mutex::new(ListenerHealth::Listening { port }),
    });
    let listener = supervisor
        .spawn(LanListener, Arc::new(LanListenerConfig {
            beacon, port, channel, sink,
            bounds: PresenceBounds::default(),
            poll: LISTENER_POLL,
        }))
        .await
        .context("start the encounter LAN listener plugin")?;
    tracing::info!(port, group = %LAN_GROUP, "encounter LAN listener installed (listen-only)");
    Ok(Some(listener))
}

/// One shape for every encounter health fact: where it listens, and the
/// error or drop counts when there are any.
fn health_detail(port: Option<u16>, error: Option<&str>, dropped: Option<(u64, u64)>) -> serde_json::Value {
    serde_json::json!({
        "transport": LAN_TRANSPORT,
        "group": LAN_GROUP.to_string(),
        "port": port,
        "error": error,
        "over_budget": dropped.map(|(over_budget, _)| over_budget),
        "rejected": dropped.map(|(_, rejected)| rejected),
    })
}

fn record_health(
    store: &shenko_store::Store,
    account: &str,
    state: &str,
    detail: serde_json::Value,
) -> Result<()> {
    store.record_channel_fact(&shenko_store::channel::NewChannelFact {
        channel: ENCOUNTER_CHANNEL_ID.to_string(),
        account: account.to_string(),
        kind: "health".to_string(),
        state: state.to_string(),
        subject_ref: None,
        detail,
    })?;
    Ok(())
}

/// Records each new encounter episode into the plugin's own ingress ledger
/// (before anything else sees it) and each health transition as a channel
/// fact the subject can read.
struct LedgerSink {
    ledger: SharedAdapterIngress,
    store: Arc<shenko_store::Store>,
    agent_id: shenko_types::ids::EntityId,
    account: String,
    port: u16,
    /// The last recorded health, so only real transitions become facts.
    last: parking_lot::Mutex<ListenerHealth>,
}

impl EncounterSink for LedgerSink {
    fn record(
        &self,
        envelope: &shenko_types::channel::ChannelEnvelope,
        raw: &serde_json::Value,
    ) -> Result<(), String> {
        // Appended and Duplicate are both durable; delivery is the ledger
        // loop's job.
        self.ledger.record(ENCOUNTER_SOURCE, envelope, raw).map(|_| ())
    }

    fn health(&self, health: ListenerHealth) {
        {
            let mut last = self.last.lock();
            if *last == health {
                return;
            }
            *last = health.clone();
        }
        let port = Some(self.port);
        let (state, detail) = match &health {
            ListenerHealth::Listening { .. } => ("listening", health_detail(port, None, None)),
            ListenerHealth::Degraded { over_budget, rejected } => {
                ("degraded", health_detail(port, None, Some((*over_budget, *rejected))))
            }
            ListenerHealth::Unavailable { error } => {
                ("unavailable", health_detail(port, Some(error), None))
            }
        };
        if let Err(error) = record_health(&self.store, &self.account, state, detail) {
            tracing::warn!(err=%error, state, "encounter health fact not recorded");
        }
        if let ListenerHealth::Unavailable { error } = health {
            journal_channel_error(
                &self.store, self.agent_id, "encounter_listener_stopped", JOURNAL_SOURCE, error,
                serde_json::json!({ "port": self.port }),
            );
        }
    }
}
