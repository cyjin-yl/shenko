//! Configured channel registry, capability disclosure and shared admission facts.
use std::{path::PathBuf, sync::Arc};

use anyhow::{Context, Result};

use crate::{runtime_adapters, runtime_encounter, runtime_napcat};
use crate::runtime_napcat::NapCatOptions;

pub(crate) struct ChannelConfig {
    pub(crate) napcat: NapCatOptions,
    pub(crate) channels_config: Option<PathBuf>,
    /// The encounter LAN port to listen on, or `None` when turned off.
    pub(crate) encounter_lan: Option<u16>,
}

pub(crate) struct ChannelServices {
    pub(crate) registry: shenko_types::channel::ChannelRegistry,
    _contacts_plugin: Option<cordis_core::FiberHandle>,
    _encounter_listener: Option<cordis_core::FiberHandle>,
}

/// The composed channel installation inputs. Grouping them keeps the
/// installer's own signature about what it does rather than how many
/// services the composition root happens to own.
pub(crate) struct ChannelInstall<'a> {
    pub(crate) supervisor: &'a shenko_kernel::Supervisor,
    pub(crate) store: &'a Arc<shenko_store::Store>,
    pub(crate) data_dir: &'a PathBuf,
    pub(crate) agent_id: shenko_types::ids::EntityId,
    pub(crate) subject_inbox: &'a Arc<shenko_subject::inbox::Inbox>,
    pub(crate) self_knowledge: Option<&'a Arc<shenko_awareness_core::SelfKnowledgeProvider>>,
    pub(crate) consumer_cancel: &'a tokio_util::sync::CancellationToken,
    pub(crate) config: ChannelConfig,
}

pub(crate) async fn install(input: ChannelInstall<'_>) -> Result<ChannelServices> {
    let ChannelInstall {
        supervisor, store, data_dir, agent_id, subject_inbox,
        self_knowledge, consumer_cancel, config,
    } = input;
    // The IM reply boundary ships as channel plugins: the live prompt
    // and parser advertise exactly the channels whose transport is
    // configured. With no NapCat endpoint no reply channel exists, so
    // the contract cannot promise an undeliverable reply. Plugins
    // register into this registry once their connector exists.
    let mut channel_registry = shenko_types::channel::ChannelRegistry::new();

    let contacts_plugin = runtime_napcat::install(runtime_napcat::NapCatInstall {
        supervisor, store, data_dir, agent_id, subject_inbox,
        channel_registry: &mut channel_registry, consumer_cancel, options: config.napcat,
    }).await?;
    runtime_adapters::install(
        store, data_dir, agent_id, subject_inbox,
        &mut channel_registry, consumer_cancel, config.channels_config,
    ).await?;
    // The receive-only encounter channel (decision 0008 §4) registers
    // before the capability tables are read, so its real listening state
    // reaches the capabilities fact and the subject's self-knowledge.
    let encounter_listener = runtime_encounter::install(runtime_encounter::EncounterInstall {
        supervisor, store, data_dir, agent_id, subject_inbox,
        registry: &mut channel_registry, consumer_cancel, lan_port: config.encounter_lan,
    }).await?;
    // Every installed channel declares what its platform can really
    // do, and the runtime records that declaration as a durable fact
    // the subject can read (RT19). The table comes
    // from the plugin contract, so the QQ plugin is described the
    // same way as the adapters: a capability nobody can reach is not
    // advertised, and an advertised one is reachable.
    let capability_tables = channel_registry.capability_tables()
        .map_err(|error| anyhow::anyhow!("channel capability tables are unavailable: {error}"))?;
    for (channel, account, capabilities) in &capability_tables {
        store.record_channel_fact(&shenko_store::channel::NewChannelFact {
            channel: channel.clone(),
            account: account.clone(),
            kind: "capabilities".to_string(),
            state: "declared".to_string(),
            subject_ref: None,
            detail: serde_json::to_value(capabilities)?,
        })?;
    }
    // The same declaration reaches the subject's own self-knowledge
    // surface, so it can read what each installed channel really
    // offers before it promises a reply or an action
    //
    if let Some(self_knowledge) = self_knowledge {
        self_knowledge.install_channel_capabilities(&capability_tables);
    }

    Ok(ChannelServices {
        registry: channel_registry,
        _contacts_plugin: contacts_plugin,
        _encounter_listener: encounter_listener,
    })
}

/// Resolve one classified envelope's attachment locators through the owning
/// plugin, then seal the delivered bytes as immutable content.
///
/// The plugin owns the platform mechanism: an installed account's
/// authenticated media call, or a read inside the media root of the host that
/// owns the bytes. The Store owns content addressing, so the caller seals
/// exactly the bytes the provider delivered and points the attachment at the
/// content digest; the provider identity (`attachment_id`, `kind`, `name`,
/// `locator`) is preserved as classified.
///
/// A locator that cannot be resolved keeps its locator — the bytes are still
/// where the platform said — and the failure is recorded as a typed,
/// subject-readable `attachment_locator` fact: the reason token says whether
/// the credential, the platform's lifetime, the byte bound or the transport
/// was responsible. The message itself is never dropped, and no accepted fact
/// is rewritten. Shared by the napcat spool admission and the adapter-source
/// admission.
pub(super) async fn prepare_channel_envelope(
    plugin: &Arc<dyn shenko_types::channel::ChannelPlugin>,
    store: &shenko_store::store::Store,
    event_id: shenko_types::ids::EntityId,
    mut envelope: shenko_types::channel::ChannelEnvelope,
) -> Result<shenko_types::channel::ChannelEnvelope> {
    for index in 0..envelope.attachments.len() {
        let attachment = envelope.attachments[index].clone();
        match plugin.resolve_attachment(&attachment).await {
            Ok(resolved) => {
                let mut attachment = resolved.attachment;
                let media_type = attachment
                    .mime
                    .clone()
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                let sealed = store
                    .cas
                    .seal_object(&resolved.bytes, &media_type, "channel_attachments", "bytes", 1)
                    .context("seal resolved channel attachment bytes")?;
                attachment.object = Some(sealed.object);
                envelope.attachments[index] = attachment;
            }
            Err(error) => {
                store.record_channel_fact(&shenko_store::channel::NewChannelFact {
                    channel: envelope.provider.clone(),
                    account: envelope.account.clone(),
                    kind: "attachment_locator".to_string(),
                    state: "pending".to_string(),
                    subject_ref: Some(event_id.to_string()),
                    detail: serde_json::json!({
                        "attachment_id": attachment.attachment_id,
                        "reason": error.token(),
                        "detail": error.to_string(),
                    }),
                })?;
            }
        }
    }
    Ok(envelope)
}


/// Journal one channel-runtime error as a durable fact of the subject's
/// history. The journal entry is NOT a delivery receipt: it
/// never retries the operation and never opens an issue by itself.
/// Independent operation unknown/conflict receipts stay on the operation
/// ledger; this only makes the unable-to-continue boundary readable.
pub(super) fn journal_channel_error(
    store: &shenko_store::store::Store,
    agent_id: shenko_types::ids::EntityId,
    kind: &str,
    source_module: &str,
    message: String,
    extra: serde_json::Value,
) {
    store.journal_runtime_error(
        agent_id,
        shenko_store::raw_session::RuntimeErrorContext {
            kind: kind.to_string(),
            source_module: source_module.to_string(),
            message,
            step_no: None,
            task_id: None,
            extra,
        },
    );
}

/// How long an acknowledgement mirror that found nothing to acknowledge waits
/// before rescanning when no commit happened. A disposition is written in the
/// same transaction as its S1 commit, so the commit sequence is the signal;
/// this bound covers rows that arrive without one, such as an import.
const ACK_MIRROR_IDLE_RESCAN: std::time::Duration = std::time::Duration::from_secs(30);

/// Paces an acknowledgement mirror that rescans unacknowledged events from
/// the start. A full cycle that acknowledged nothing repeats only after the
/// commit sequence moved or `ACK_MIRROR_IDLE_RESCAN` passed, so pending
/// events that wait for the subject do not cost a Store lookup each per tick.
#[derive(Default)]
pub(crate) struct AckMirrorPace {
    scanning: bool,
    cycle_seq: u64,
    acked: bool,
    idle: Option<(u64, std::time::Instant)>,
}

impl AckMirrorPace {
    /// Whether to read the next page now. Starts a cycle when due.
    pub(crate) fn due(&mut self, store: &shenko_store::store::Store) -> Result<bool> {
        if self.scanning {
            return Ok(true);
        }
        let seq = store.current_commit_seq()?;
        if self.idle.is_some_and(|(idle_seq, since)| idle_seq == seq && since.elapsed() < ACK_MIRROR_IDLE_RESCAN) {
            return Ok(false);
        }
        *self = Self { scanning: true, cycle_seq: seq, acked: false, idle: None };
        Ok(true)
    }

    pub(crate) fn acked(&mut self) {
        self.acked = true;
    }

    /// The cycle reached the end of the unacknowledged events.
    pub(crate) fn finished(&mut self) {
        self.scanning = false;
        if !self.acked {
            self.idle = Some((self.cycle_seq, std::time::Instant::now()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AckMirrorPace;
    use shenko_types::store::WriteBatch;

    /// An idle pass waits for a commit; an acknowledging pass does not.
    #[test]
    fn ack_mirror_rescans_after_a_commit_or_an_acknowledgement() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-ack-pace-{}", shenko_types::ids::EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = shenko_store::store::Store::open(dir.join("store.db"), dir.join("cas"))?;
        let mut pace = AckMirrorPace::default();
        assert!(pace.due(&store)?);
        assert!(pace.due(&store)?, "a pass continues until it reaches the end");
        pace.finished();
        assert!(!pace.due(&store)?, "an idle pass is not repeated without a commit");
        store.commit(WriteBatch::new())?;
        assert!(pace.due(&store)?, "a commit can add a disposition");
        pace.acked();
        pace.finished();
        assert!(pace.due(&store)?, "a pass that acknowledged something repeats at once");
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
