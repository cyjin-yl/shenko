//! Configured channel registry, capability disclosure and shared admission facts.
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use anyhow::{Context, Result};

use crate::{runtime_adapters, runtime_encounter, runtime_napcat};
use crate::runtime_napcat::NapCatOptions;

/// Explicit allowlist of optional external IM channel adapter `inbox_events.source`
/// labels. Only sources in this list that are absent from the runtime's wired
/// channel set are eligible for unwired-channel inbox archival. Internal/core
/// sources (`web_ui`, `commit-authority`, `commit-authority-reconciliation`,
/// `native-child`, `encounter`, `system`, etc.) are never in this list.
pub(crate) const KNOWN_EXTERNAL_CHANNEL_SOURCES: &[&str] = &[
    shenko_channel_napcat::QQ_SOURCE,
    shenko_channel_adapters::qq_official::events::QQ_OFFICIAL_SOURCE,
    shenko_channel_adapters::ilink::events::ILINK_SOURCE,
    shenko_channel_adapters::feishu::events::FEISHU_SOURCE,
    shenko_channel_adapters::discord_live::DISCORD_SOURCE,
];

pub(crate) struct ChannelConfig {
    pub(crate) napcat: NapCatOptions,
    pub(crate) channels_config: Option<PathBuf>,
    /// The encounter LAN port to listen on, or `None` when turned off.
    pub(crate) encounter_lan: Option<u16>,
}

impl ChannelConfig {
    /// These options as the environment `start` reads them from, so the
    /// successor of an update serves the same channels.
    pub(crate) fn start_environment(&self) -> Vec<(&'static str, std::ffi::OsString)> {
        let napcat = &self.napcat;
        let admins: Vec<String> = napcat.napcat_admin_qq.iter().map(u64::to_string).collect();
        let encounter_lan = crate::EncounterLan(self.encounter_lan).to_string();
        [
            ("NAPCAT_WS_URL", napcat.napcat.clone().map(Into::into)),
            ("NAPCAT_BOT_QQ", napcat.napcat_account.map(|account| account.to_string().into())),
            ("NAPCAT_ACCESS_TOKEN", napcat.napcat_access_token.clone().map(Into::into)),
            ("NAPCAT_ADMIN_QQ", (!admins.is_empty()).then(|| admins.join(",").into())),
            ("NAPCAT_FILE_ROOT", napcat.napcat_file_root.clone().map(Into::into)),
            ("NAPCAT_FILE_HOST", napcat.napcat_file_host.clone().map(Into::into)),
            ("NAPCAT_CLI_URL", napcat.napcat_cli_url.clone().map(Into::into)),
            ("SHENKO_CHANNELS_CONFIG", self.channels_config.clone().map(Into::into)),
            ("SHENKO_ENCOUNTER_LAN", Some(encounter_lan.into())),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some((name, value?)))
        .collect()
    }
}

pub(crate) struct ChannelServices {
    pub(crate) registry: shenko_types::channel::ChannelRegistry,
    wired_sources: BTreeSet<String>,
    _napcat_queries: Vec<cordis_core::FiberHandle>,
    _encounter_listener: Option<cordis_core::FiberHandle>,
}

impl ChannelServices {
    pub(crate) fn wired_sources(&self) -> &BTreeSet<String> {
        &self.wired_sources
    }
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

    let napcat_queries = runtime_napcat::install(runtime_napcat::NapCatInstall {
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
    let wired_sources = wired_sources_from_registry(&channel_registry);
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
        wired_sources,
        _napcat_queries: napcat_queries,
        _encounter_listener: encounter_listener,
    })
}

/// Collect the durable inbox source labels owned by registered reply channel
/// plugins. Receive-only ingress (such as `--napcat-cli-url` without a NapCat
/// connector) deliberately skips plugin registration and is therefore never
/// classified as wired.
pub(crate) fn wired_sources_from_registry(
    registry: &shenko_types::channel::ChannelRegistry,
) -> BTreeSet<String> {
    let mut wired_sources = BTreeSet::new();
    for plugin in registry.plugins() {
        for source in plugin.sources() {
            wired_sources.insert(source.clone());
        }
    }
    wired_sources
}

/// Return the known external channel adapter sources that are NOT wired in this
/// runtime. Internal/core sources and currently wired channels are never returned.
pub(crate) fn unwired_external_channel_sources(
    wired_sources: &BTreeSet<String>,
) -> Vec<&'static str> {
    KNOWN_EXTERNAL_CHANNEL_SOURCES
        .iter()
        .copied()
        .filter(|source| !wired_sources.contains(*source))
        .collect()
}

/// How far back a channel that is wired again gets its archived messages. An
/// older conversation is history to read, not a message waiting for an answer.
const RESTORED_BACKLOG_DAYS: i64 = 1;

/// Return the recent messages that were archived while a now wired channel was
/// absent, and record the change as a channel fact.
pub(crate) fn restore_wired_channel_inbox(
    store: &shenko_store::Store,
    agent_id: shenko_types::ids::EntityId,
    wired_sources: &BTreeSet<String>,
) -> Result<()> {
    let wired: Vec<&str> = wired_sources.iter().map(String::as_str).collect();
    let since = chrono::Utc::now() - chrono::Duration::days(RESTORED_BACKLOG_DAYS);
    let restored = store.restore_wired_channel_inbox(agent_id, &wired, since)?;
    if !restored.is_empty() {
        tracing::info!(per_source = ?restored, "restored archived inbox backlog of wired channels");
        record_archive_facts(store, agent_id, &restored, "wired", "restored");
    }
    Ok(())
}

/// Archive the pending backlog of unwired channels in bounded batches, and
/// record the change as a channel fact.
pub(crate) fn archive_unwired_channel_inbox(
    store: &shenko_store::Store,
    agent_id: shenko_types::ids::EntityId,
    wired_sources: &BTreeSet<String>,
) -> Result<shenko_store::UnwiredChannelArchiveReport> {
    let unwired = unwired_external_channel_sources(wired_sources);
    let report = store.archive_unwired_channel_inbox(
        agent_id,
        &unwired,
        shenko_store::DEFAULT_ARCHIVE_BATCH_SIZE,
    )?;
    if report.archived > 0 {
        tracing::info!(
            archived = report.archived,
            batches = report.batches,
            per_source = ?report.per_source,
            wired_sources = ?wired_sources,
            "archived unwired external channel inbox backlog"
        );
        record_archive_facts(store, agent_id, &report.per_source, "unwired", "archived");
    }
    Ok(report)
}

fn record_archive_facts(
    store: &shenko_store::Store,
    agent_id: shenko_types::ids::EntityId,
    per_source: &std::collections::BTreeMap<String, u64>,
    account: &str,
    state: &str,
) {
    for (source, count) in per_source {
        if let Err(error) = store.record_channel_fact(&shenko_store::channel::NewChannelFact {
            channel: source.clone(),
            account: account.to_string(),
            kind: "unwired_inbox_archive".to_string(),
            state: state.to_string(),
            subject_ref: Some(agent_id.to_string()),
            detail: serde_json::json!({
                "source": source,
                (format!("{state}_count")): count,
                "reason": shenko_store::ARCHIVED_UNWIRED_CHANNEL_REASON,
            }),
        }) {
            tracing::warn!(err=%error, source, "unwired inbox archive channel fact not recorded");
        }
    }
}

/// What the bytes are. Platforms often name only a kind, and call an animated
/// picture an image or even a JPEG.
fn media_type(attachment: &shenko_types::channel::ChannelAttachment, bytes: &[u8]) -> String {
    if bytes.starts_with(b"GIF8") {
        return "image/gif".into();
    }
    match (attachment.mime.as_deref().map(str::trim), attachment.kind.as_str()) {
        (Some(mime), _) if mime.contains('/') => mime.to_ascii_lowercase(),
        (_, "voice" | "record" | "audio") => "audio/unknown".into(),
        (_, "video") => "video/unknown".into(),
        _ => "application/octet-stream".into(),
    }
}

/// How long one message waits in total for its attachments to be perceived.
///
/// The sense host still bounds each call; this shared budget keeps a message
/// with several attachments from multiplying that wait.
const MESSAGE_SENSE_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Wait for one attachment's senses inside the message's remaining budget.
/// Running out of budget is an ordinary answer: the attachment keeps its
/// sealed object and the subject can open it itself.
async fn perceive_within(
    senses: &shenko_types::channel::Senses,
    object: &shenko_types::object::ObjectRef,
    media_type: &str,
    remaining: std::time::Duration,
) -> Vec<shenko_types::channel::Perceived> {
    if remaining.is_zero() {
        tracing::info!(media_type, "message sense budget exhausted before this attachment");
        return Vec::new();
    }
    match tokio::time::timeout(remaining, senses.perceive(object, media_type)).await {
        Ok(perceived) => perceived,
        Err(_) => {
            tracing::info!(media_type, "message sense budget exhausted while waiting for this attachment");
            Vec::new()
        }
    }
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
    senses: &shenko_types::channel::Senses,
    store: &shenko_store::store::Store,
    event_id: shenko_types::ids::EntityId,
    envelope: shenko_types::channel::ChannelEnvelope,
) -> Result<shenko_types::channel::ChannelEnvelope> {
    prepare_channel_envelope_with_budget(plugin, senses, store, event_id, envelope, MESSAGE_SENSE_LIMIT).await
}

async fn prepare_channel_envelope_with_budget(
    plugin: &Arc<dyn shenko_types::channel::ChannelPlugin>,
    senses: &shenko_types::channel::Senses,
    store: &shenko_store::store::Store,
    event_id: shenko_types::ids::EntityId,
    mut envelope: shenko_types::channel::ChannelEnvelope,
    sense_limit: std::time::Duration,
) -> Result<shenko_types::channel::ChannelEnvelope> {
    let sense_deadline = tokio::time::Instant::now() + sense_limit;
    for index in 0..envelope.attachments.len() {
        let attachment = envelope.attachments[index].clone();
        match plugin.resolve_attachment(&attachment).await {
            Ok(resolved) => {
                let mut attachment = resolved.attachment;
                let media_type = media_type(&attachment, &resolved.bytes);
                let sealed = store
                    .cas
                    .seal_object(&resolved.bytes, &media_type, "channel_attachments", "bytes", 1)
                    .context("seal resolved channel attachment bytes")?;
                attachment.perceived = perceive_within(
                    senses,
                    &sealed.object,
                    &media_type,
                    sense_deadline.saturating_duration_since(tokio::time::Instant::now()),
                )
                .await;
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

    fn init_subject_for_test(store: &shenko_store::store::Store) -> anyhow::Result<shenko_types::ids::EntityId> {
        use shenko_types::{
            commit::CommitRef,
            ids::*,
            subject::{
                GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep,
                SubjectStepState,
            },
            task::TaskRecord,
        };
        let agent_id = EntityId::new();
        let branch_id = BranchId::new();
        let genesis_id = EntityId::new();
        let first_step_id = EntityId::new();
        let ledger_id = store.ledger.ledger_id();
        let dummy = store
            .cas
            .seal_object(b"{}", "application/json", "genesis", "json", 1)?
            .object;
        let commit = CommitRef::new(ledger_id, LedgerSeq(0));
        let genesis = SubjectGenesis {
            genesis_id,
            subject_id: agent_id,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: dummy.clone(),
            initial_profile_ref: dummy.clone(),
            home_manifest_ref: dummy.clone(),
            bootstrap_event_ref: dummy.clone(),
            created_commit: commit,
        };
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id,
            branch_id: branch_id.clone(),
            subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration::default(),
            genesis_ref: GenesisRef { ledger_id, genesis_id },
            committed_step_no: 0,
            committed_step_id: None,
            committed_at: commit,
            next_step_id: first_step_id,
            mode: SubjectMode::Active,
            mode_reason_ref: None,
            record_revision: RecordRevision(0),
        };
        let first_step = SubjectStep {
            step_id: first_step_id,
            branch_id,
            step_no: 1,
            expected_parent_commit: commit,
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration::default(),
            state: SubjectStepState::Planned,
            input_plan_ref: None,
            context_revision: None,
            active_request_id: None,
            active_attempt_id: None,
            model_result_ref: None,
            model_outcome_ref: None,
            decision_ref: None,
            commit_ref: None,
            retry_reason_ref: None,
            record_revision: RecordRevision(0),
            created_by_step_id: None,
        };
        let root_task =
            TaskRecord::subject_root(head.subject_root_task_id, agent_id, dummy, commit);
        store.initialize_genesis(&genesis, &head, &first_step, &root_task)?;
        Ok(agent_id)
    }

    #[test]
    fn archives_napcat_backlog_when_only_qqofficial_is_wired_and_is_idempotent() -> anyhow::Result<()> {
        use std::collections::BTreeSet;
        use shenko_types::{
            ids::EntityId,
            inbox::{InboxEvent, InboxEventKind},
        };

        let dir = std::env::temp_dir().join(format!("shenko-unwired-runtime-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = shenko_store::store::Store::open(dir.join("store.db"), dir.join("cas"))?;
        let agent = init_subject_for_test(&store)?;

        let admit = |kind: InboxEventKind, source: &str, text: &str| -> anyhow::Result<EntityId> {
            let id = EntityId::new();
            store.retain_inbox_event(
                agent,
                &InboxEvent {
                    event_id: id,
                    kind,
                    payload: serde_json::json!({ "text": text }),
                    created_at: chrono::Utc::now(),
                    source: source.to_string(),
                },
            )?;
            Ok(id)
        };

        let old_id = admit(InboxEventKind::Message, "napcat", "old napcat")?;
        rusqlite::Connection::open(dir.join("store.db"))?.execute(
            "UPDATE inbox_events SET created_at=datetime('now','-2 days') WHERE event_id=?1",
            [old_id.to_string()],
        )?;
        let napcat_id = admit(InboxEventKind::Message, "napcat", "stale napcat")?;
        let qqofficial_id = admit(InboxEventKind::Message, "qqofficial", "live qq official")?;
        let web_id = admit(InboxEventKind::Message, "web_ui", "live web ui")?;
        let encounter_id = admit(InboxEventKind::Message, "encounter", "live encounter")?;
        let authority_id = admit(InboxEventKind::SystemEvent, "commit-authority", "ctrl")?;
        let native_child_id = admit(InboxEventKind::SystemEvent, "native-child", "child")?;

        let wired = BTreeSet::from(["qqofficial".to_string(), "encounter".to_string()]);
        let report = super::archive_unwired_channel_inbox(&store, agent, &wired)?;
        assert_eq!(report.archived, 2);
        assert_eq!(report.per_source.get("napcat"), Some(&2));

        let pending: Vec<EntityId> = store
            .pending_inbox_events(agent, 32)?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert!(!pending.contains(&napcat_id));
        assert!(pending.contains(&qqofficial_id));
        assert!(pending.contains(&web_id));
        assert!(pending.contains(&encounter_id));
        assert!(pending.contains(&native_child_id));
        // commit-authority is preserved untouched in inbox_events (never archived)
        assert!(store.inbox_event_original(agent, authority_id)?.is_some());
        assert!(store.inbox_event_original(agent, napcat_id)?.is_some());
        assert_eq!(store.event_disposition_commit(agent, napcat_id)?, None);

        // Idempotent on restart/re-run.
        let again = super::archive_unwired_channel_inbox(&store, agent, &wired)?;
        assert_eq!(again.archived, 0);

        // Wiring the channel again returns only its recent messages.
        let rewired = BTreeSet::from(["napcat".to_string(), "qqofficial".to_string()]);
        super::restore_wired_channel_inbox(&store, agent, &rewired)?;
        let pending = store.pending_inbox_events(agent, 32)?;
        assert!(pending.iter().any(|(id, _)| *id == napcat_id));
        assert!(!pending.iter().any(|(id, _)| *id == old_id));
        assert_eq!(store.archived_unwired_inbox_summary(agent)?[0].count, 1);
        // A later removal archives the same row again.
        assert_eq!(super::archive_unwired_channel_inbox(&store, agent, &wired)?.archived, 1);

        drop(store);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn message_sense_budget_is_shared_across_attachments() -> anyhow::Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Duration;

        use serde_json::Value;
        use shenko_types::{
            capabilities::ChannelCapabilities,
            channel::{
                AttachmentError, BoxFuture, ChannelAttachment, ChannelDispatch, ChannelEnvelope,
                ChannelError, ChannelPlugin, ChannelReceipt, Perceived, ReplyKind,
                ResolvedAttachment, Sense, Senses,
            },
            ids::EntityId,
            object::ObjectRef,
            output::PublicationTarget,
        };

        struct SlowSense {
            calls: AtomicUsize,
        }

        impl Sense for SlowSense {
            fn perceive(&self, _object: ObjectRef, _media_type: String) -> BoxFuture<'static, Vec<Perceived>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    vec![Perceived {
                        by: "slow".into(),
                        text: "seen".into(),
                        images: Vec::new(),
                        moments: Vec::new(),
                    }]
                })
            }
        }

        struct FakeChannel;

        impl ChannelPlugin for FakeChannel {
            fn channel_id(&self) -> &str {
                "test"
            }

            fn account_scope(&self) -> String {
                "test:1".into()
            }

            fn capabilities(&self) -> ChannelCapabilities {
                ChannelCapabilities {
                    direct: false,
                    group: false,
                    thread: false,
                    guild_channel: false,
                    rich_text: false,
                    message_reference: false,
                    send_image: false,
                    mention_all: false,
                    attachments: true,
                    edit: false,
                    retract: false,
                    typing: false,
                    proactive: false,
                    administration: false,
                    notes: Vec::new(),
                }
            }

            fn sources(&self) -> &[String] {
                &[]
            }

            fn kinds(&self) -> &[ReplyKind] {
                &[]
            }

            fn prompt_names(&self) -> &str {
                "test"
            }

            fn classify(&self, _source: &str, _raw: &Value) -> Option<ChannelEnvelope> {
                None
            }

            fn staged_text(&self, _envelope: &ChannelEnvelope) -> String {
                String::new()
            }

            fn resolve_reply(&self, _kind: &str, _id: &str) -> Option<PublicationTarget> {
                None
            }

            fn describe(
                &self,
                _target: &PublicationTarget,
                _content: &str,
            ) -> Result<ChannelDispatch, ChannelError> {
                Err(ChannelError::UnsupportedTarget {
                    channel: "test".into(),
                    kind: "test".into(),
                })
            }

            fn dispatch(
                &self,
                _dispatch: &ChannelDispatch,
                _content: &str,
            ) -> BoxFuture<'static, Result<ChannelReceipt, ChannelError>> {
                Box::pin(async {
                    Err(ChannelError::UnsupportedTarget {
                        channel: "test".into(),
                        kind: "test".into(),
                    })
                })
            }

            fn resolve_attachment(
                &self,
                attachment: &ChannelAttachment,
            ) -> BoxFuture<'static, Result<ResolvedAttachment, AttachmentError>> {
                let attachment = attachment.clone();
                Box::pin(async move {
                    Ok(ResolvedAttachment {
                        attachment,
                        bytes: b"media".to_vec(),
                    })
                })
            }
        }

        let dir = std::env::temp_dir().join(format!("shenko-sense-budget-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = shenko_store::store::Store::open(dir.join("store.db"), dir.join("cas"))?;
        let sense = Arc::new(SlowSense {
            calls: AtomicUsize::new(0),
        });
        let senses = Senses::default();
        senses.connect(sense.clone());
        let plugin: Arc<dyn ChannelPlugin> = Arc::new(FakeChannel);
        let attachment = |id: &str| {
            serde_json::json!({
                "attachment_id": id,
                "kind": "image",
                "mime": "image/png",
                "locator": {"kind": "test"}
            })
        };
        let envelope: ChannelEnvelope = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "provider": "test",
            "account": "test:1",
            "transport_identity_domain": "test",
            "message_id": "m1",
            "received_at": chrono::Utc::now(),
            "actor": {"platform_id": "u1"},
            "content": {"text": "three pictures"},
            "attachments": [attachment("a1"), attachment("a2"), attachment("a3")]
        }))?;

        let start = tokio::time::Instant::now();
        let prepared = super::prepare_channel_envelope_with_budget(
            &plugin,
            &senses,
            &store,
            EntityId::new(),
            envelope,
            Duration::from_millis(100),
        )
        .await?;

        assert_eq!(
            start.elapsed(),
            Duration::from_millis(100),
            "all attachments of one message share the budget"
        );
        assert_eq!(
            sense.calls.load(Ordering::SeqCst),
            2,
            "an attachment after the budget is spent never starts perception"
        );
        assert_eq!(prepared.attachments[0].perceived.len(), 1);
        assert!(
            prepared.attachments[1].perceived.is_empty(),
            "an attachment cut off by the budget keeps no partial perception"
        );
        assert!(prepared.attachments[2].perceived.is_empty());
        assert!(
            prepared.attachments.iter().all(|attachment| attachment.object.is_some()),
            "every resolved attachment still carries its sealed object"
        );

        drop(store);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn never_archives_napcat_when_napcat_channel_is_wired() -> anyhow::Result<()> {
        use shenko_types::{
            ids::EntityId,
            inbox::{InboxEvent, InboxEventKind},
        };

        let dir = std::env::temp_dir().join(format!("shenko-wired-napcat-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = shenko_store::store::Store::open(dir.join("store.db"), dir.join("cas"))?;
        let agent = init_subject_for_test(&store)?;

        let napcat_id = EntityId::new();
        store.retain_inbox_event(
            agent,
            &InboxEvent {
                event_id: napcat_id,
                kind: InboxEventKind::Message,
                payload: serde_json::json!({ "text": "active napcat message" }),
                created_at: chrono::Utc::now(),
                source: "napcat".to_string(),
            },
        )?;

        // Receive-only ingress (no NapCat reply plugin registered in
        // `ChannelRegistry`) must classify `napcat` as unwired; registering
        // `NapCatChannel` makes `napcat` wired so its messages are never archived.
        let receive_only =
            super::wired_sources_from_registry(&shenko_types::channel::ChannelRegistry::new());
        assert!(super::unwired_external_channel_sources(&receive_only).contains(&"napcat"));

        let mut wired =
            super::wired_sources_from_registry(&shenko_channel_napcat::qq_test_registry());
        wired.insert("qqofficial".to_string());
        assert!(wired.contains("napcat"));
        assert!(!super::unwired_external_channel_sources(&wired).contains(&"napcat"));
        let report = super::archive_unwired_channel_inbox(&store, agent, &wired)?;
        assert_eq!(report.archived, 0);
        assert!(store.archived_unwired_inbox_summary(agent)?.is_empty());
        assert!(
            store
                .pending_inbox_events(agent, 16)?
                .iter()
                .any(|(id, _)| *id == napcat_id)
        );

        drop(store);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
