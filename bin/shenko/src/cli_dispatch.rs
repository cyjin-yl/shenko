//! CLI command dispatch; live startup enters the same composed runtime as embeddings.
use std::{path::PathBuf, sync::Arc};

use anyhow::{Context, Result};
use shenko_identity::IdentityService;
use shenko_types::identity::{IdentityChange, IdentityProvenance, IdentitySource};
use tracing::info;

use crate::Command;
use crate::cli::{AdminCommand, ContactsCommand, RuntimeCommand};
use crate::{compat, context_policy, node_sync, obelisk, runtime_channels, runtime_lifecycle, runtime_napcat, runtime_start, update_control};
use crate::cli_browser::browser_batch;
use crate::cli_channels::channels_command;
use crate::cli_root::root_command;
use crate::cli_tools::tool_command;
use crate::runtime_bootstrap::{create_data_directory_async, open_installation_store};
use crate::runtime_plugins::{install_native_definitions, spawn_media_services};

pub(crate) fn reconcile_qq_unknown_cli(
    data_dir: &std::path::Path,
) -> Result<crate::runtime_publications::QqUnknownReconcileReport> {
    crate::runtime_bootstrap::create_data_directory(data_dir)?;
    let canonical = data_dir.canonicalize()?;
    // Acquire the advisory directory lock before opening or mutating the store
    // so offline reconciliation never races a live runtime owning this
    // installation.
    let _owner = crate::runtime_owner::RuntimeOwner::try_acquire(&canonical).with_context(|| {
        format!(
            "refusing --reconcile-qq-unknown while another Shenko runtime owns {}",
            canonical.display()
        )
    })?;
    let store = open_installation_store(&canonical)?;
    let mut report =
        crate::runtime_publications::reconcile_qq_official_unknown_receipts(&store)?;
    if store.get_existing_agent_id()?.is_some() {
        store.start_subject_dispatcher()?;
        crate::runtime_publications::settle_reconciled_publications(&store)?;
        report.intents_settled = true;
    }
    Ok(report)
}

pub(crate) fn archive_unwired_inbox_cli(
    data_dir: &std::path::Path,
    channels_config: Option<PathBuf>,
    wired_source: Vec<String>,
) -> Result<shenko_store::UnwiredChannelArchiveReport> {
    anyhow::ensure!(
        channels_config.is_some() || !wired_source.is_empty(),
        "--archive-unwired-inbox requires --channels-config <path> and/or --wired-source <source> so active channels are never archived"
    );
    let mut wired = std::collections::BTreeSet::new();
    if let Some(path) = channels_config {
        let file = shenko_channel_adapters::AdapterConfigFile::load(&path)
            .map_err(|error| anyhow::anyhow!(error))?;
        for source in file.wired_sources() {
            wired.insert(source.to_string());
        }
    }
    for source in wired_source {
        let trimmed = source.trim();
        anyhow::ensure!(!trimmed.is_empty(), "--wired-source must not be empty");
        anyhow::ensure!(
            runtime_channels::KNOWN_EXTERNAL_CHANNEL_SOURCES.contains(&trimmed),
            "unknown --wired-source `{trimmed}`; expected one of: {}",
            runtime_channels::KNOWN_EXTERNAL_CHANNEL_SOURCES.join(", ")
        );
        wired.insert(trimmed.to_string());
    }
    crate::runtime_bootstrap::create_data_directory(data_dir)?;
    let canonical = data_dir.canonicalize()?;
    let _owner = crate::runtime_owner::RuntimeOwner::try_acquire(&canonical).with_context(|| {
        format!(
            "refusing --archive-unwired-inbox while another Shenko runtime owns {}",
            canonical.display()
        )
    })?;
    let store = open_installation_store(&canonical)?;
    let agent_id = store
        .get_existing_agent_id()?
        .ok_or_else(|| anyhow::anyhow!("no instance yet; run `shenko start` first"))?;
    runtime_channels::archive_unwired_channel_inbox(&store, agent_id, &wired)
}

pub(crate) fn configured_ssh_public_identity_output(command: &Command) -> Result<Option<String>> {
    let Command::SshPublicIdentity { installation, target } = command else { return Ok(None); };
    let observed = shenko_exec_ssh::NativeSshFileTargetConfig::inspect_public_identity(installation, target)?;
    Ok(Some(serde_json::to_string_pretty(&observed)?))
}


pub(crate) async fn dispatch(
    command: Command,
    data_dir: PathBuf,
    supervisor: &shenko_kernel::Supervisor,
    identity_context: &cordis_core::Context,
    identity_service: &IdentityService,
    state: &mut runtime_lifecycle::RuntimeState,
) -> Result<()> {
    match command {
        Command::Maintenance { .. } | Command::SshPublicIdentity { .. } => {
            anyhow::bail!("offline command must complete before runtime setup");
        }
        Command::CompleteUpdate { request, digest } => {
            update_control::complete_handoff(request, digest, data_dir.clone()).await?;
        }
        Command::Channels { command } => channels_command(command).await?,
        Command::Node => node_sync::node_command(&data_dir)?,
        Command::Tool { command } => tool_command(&data_dir, command)?,
        Command::Capabilities => {
            // Real discovery, not a static list: the same installation path
            // the running agent uses is executed here, and the answer comes
            // from the live registry the plugins registered into.
            let db_path = crate::runtime_bootstrap::installation_db_path(&data_dir)?;
            anyhow::ensure!(
                db_path.is_file(),
                "no installed runtime in this data directory"
            );
            let store = Arc::new(open_installation_store(&data_dir)?);
            let agent_id = store.get_existing_agent_id()?
                .context("no initialized subject in this data directory")?;
            let bootstrap = shenko_seed::Bootstrap::new(shenko_seed::SeedConfig {
                data_dir: data_dir.clone(),
                ..Default::default()
            });
            let prepared_home = bootstrap.prepare(store.installation_id_for_subject(agent_id)?)?;
            prepared_home.record_local_provisioning(&store)?;
            let wasi_mounts = prepared_home.manifest.mounts.clone();
            drop(prepared_home);
            // The same media services the running agent publishes, so a
            // definition reported here is bound to the real runtime instead of
            // a name. No subject loop drains a discovery process, so the wake
            // channel has no receiver: an admission would honestly report
            // `pending` (its durable row already carries the fact) instead of
            // claiming a live queue.
            let (discovery_wake, discovery_wake_receiver) = tokio::sync::mpsc::channel(1024);
            drop(discovery_wake_receiver);
            let media = spawn_media_services(
                supervisor,
                &store,
                &data_dir,
                agent_id,
                discovery_wake,
            )
            .await?;
            let installed = install_native_definitions(
                supervisor,
                &store,
                &data_dir,
                wasi_mounts,
                &media,
            )
            .await?;
            // Discovery runs the same installation path as the agent: an
            // adapter this installation has enabled is registered here too,
            // so the printed providers are the ones the process would use.
            let discovery_node = Arc::new(parking_lot::Mutex::new(node_sync::open_node(
                &data_dir,
                &store,
            )?));
            let _compat_plugins = compat::spawn_adapters(
                supervisor,
                Arc::clone(&store),
                Arc::clone(&discovery_node),
                &data_dir,
            )
            .await?;
            let _obelisk_plugin = obelisk::spawn(supervisor, Arc::clone(&store), discovery_node, &data_dir).await?;
            let view = supervisor.runtime.view();
            let contracts = supervisor.hooks.contracts();
            let binding = supervisor.hooks.binding();
            // The capability changes the installation just produced are real
            // hook events. Dispatch them here and report the receipts, so the
            // discovery view and the graph agree about what happened.
            let dispatches = supervisor.hooks.drain_pending().await;
            let changes = supervisor.runtime.drain_changes();
            let report = serde_json::json!({
                "runtime_revision": view.revision,
                "capability_revision": supervisor.runtime.capability_revision(),
                "hook_graph": {
                    "digest": binding.graph_digest.to_string(),
                    "revision": binding.revision,
                    "points": binding.point_ids,
                    "live_leases": supervisor.hooks.live_leases(binding.revision),
                },
                "hook_points": contracts
                    .iter()
                    .map(|(point, contract)| serde_json::json!({
                        "point": point.as_str(),
                        "major": contract.major,
                        "mode": contract.mode,
                        "timeout_ms": contract.timeout_ms,
                        "failure": contract.failure,
                        "writable_paths": contract.writable_paths,
                        "writable_slots": contract.writable_slots,
                    }))
                    .collect::<Vec<_>>(),
                "providers": view.providers,
                "capabilities": view.capabilities,
                "help": view.help,
                "runtime_changes": changes,
                "runtime_changes_dropped": supervisor.runtime.dropped_changes(),
                "hook_dispatches": dispatches
                    .iter()
                    .map(|dispatch| serde_json::json!({
                        "dispatch_id": dispatch.dispatch_id,
                        "point": dispatch.point.as_str(),
                        "generation": dispatch.generation,
                        "graph_digest": dispatch.graph_digest.to_string(),
                        "results": dispatch.results.len(),
                        "stopped_early": dispatch.stopped_early,
                    }))
                    .collect::<Vec<_>>(),
                "native_definitions": installed.native_child.installed_definitions(),
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::Context { command } => context_policy::command(&data_dir, command)?,
        #[cfg(feature = "compat-mcp")]
        Command::Plugin { command } => crate::plugins::command(&data_dir, command)?,
        Command::Compat { command } => compat::command(&data_dir, command).await?,
        Command::History { command } => obelisk::command(&data_dir, command).await?,
        Command::Admin { command } => {
            create_data_directory_async(&data_dir).await?;
            let store = open_installation_store(&data_dir)?;
            let agent_id = store
                .get_existing_agent_id()?
                .ok_or_else(|| anyhow::anyhow!("no instance yet; run `shenko start` first"))?;
            match command {
                AdminCommand::Grant {
                    person,
                    platform_account,
                    granted_by,
                    reason,
                } => {
                    let input =
                        admin_input(person, platform_account, true, granted_by, reason)?;
                    let fact = store.set_admin_fact(agent_id, &input)?;
                    println!("{}", serde_json::to_string_pretty(&fact)?);
                }
                AdminCommand::Revoke {
                    person,
                    platform_account,
                    granted_by,
                    reason,
                } => {
                    let input =
                        admin_input(person, platform_account, false, granted_by, reason)?;
                    let fact = store.set_admin_fact(agent_id, &input)?;
                    println!("{}", serde_json::to_string_pretty(&fact)?);
                }
                AdminCommand::List => {
                    let facts = store.list_admin_facts(agent_id)?;
                    println!("{}", serde_json::to_string_pretty(&facts)?);
                }
            }
        }
        Command::Contacts { command } => {
            create_data_directory_async(&data_dir).await?;
            let store = open_installation_store(&data_dir)?;
            let agent_id = store
                .get_existing_agent_id()?
                .ok_or_else(|| anyhow::anyhow!("no instance yet; run `shenko start` first"))?;
            match command {
                ContactsCommand::LifeImport {
                    life_dir,
                    ranks,
                    dry_run,
                } => {
                    let entries =
                        shenko_exec_host::read_people_catalog(&life_dir.join("catalog/people"))?;
                    let rank_records = ranks
                        .as_deref()
                        .map(shenko_exec_host::read_ranks_export)
                        .transpose()?;
                    if dry_run {
                        let mut report = shenko_exec_host::LifeImportReport {
                            persons_seen: entries.len(),
                            persons_created: 0,
                            persons_updated: 0,
                            claims_admitted: 0,
                            claims_replayed: 0,
                            ranks_seen: rank_records.as_ref().map(Vec::len).unwrap_or(0),
                            ranks_admitted: 0,
                            ranks_replayed: 0,
                            links: 0,
                            skipped: Vec::new(),
                        };
                        for entry in &entries {
                            if entry.life_person_id.trim().is_empty() {
                                report.skipped.push("entry without id".into());
                            }
                        }
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        let adapter = shenko_exec_host::LifeIdentityAdapter::new(Arc::new(store));
                        let mut report = adapter.import_people(agent_id, &entries)?;
                        if let Some(records) = &rank_records {
                            let rank_report = adapter.import_ranks(agent_id, records)?;
                            report.ranks_seen = rank_report.ranks_seen;
                            report.ranks_admitted = rank_report.ranks_admitted;
                            report.ranks_replayed = rank_report.ranks_replayed;
                            report.links = rank_report.links;
                            report.skipped.extend(rank_report.skipped);
                        }
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    }
                }
                ContactsCommand::Lookup {
                    person,
                    platform_account,
                    alias,
                } => {
                    let views = match (person, platform_account, alias) {
                        (Some(person), None, None) => {
                            store
                                .person_view(agent_id, person)?
                                .into_iter()
                                .collect::<Vec<_>>()
                        }
                        (None, Some(account), None) => {
                            store.person_by_platform_account(
                                agent_id,
                                &parse_platform_account(&account)?,
                            )?
                        }
                        (None, None, Some(alias)) => store.person_by_alias(agent_id, &alias)?,
                        _ => anyhow::bail!("give exactly one of --person, --platform-account or --alias"),
                    };
                    println!("{}", serde_json::to_string_pretty(&views)?);
                }
                ContactsCommand::Bind {
                    display_name,
                    provider,
                    account,
                    tenant,
                    user_id,
                    relation,
                    person_id,
                    grant_admin,
                    granted_by,
                    reason,
                } => {
                    let report = bind_contact(
                        &store,
                        agent_id,
                        ContactBindArgs {
                            display_name,
                            provider,
                            account,
                            tenant,
                            user_id,
                            relation,
                            person_id,
                            grant_admin,
                            granted_by,
                            reason,
                        },
                    )?;
                    println!("{}", serde_json::to_string_pretty(&report)?);
                }
            }
        }
        Command::Sync { command } => node_sync::run(command, data_dir.clone()).await?,
        Command::Browser { file } => browser_batch(&data_dir, file.as_deref()).await?,
        Command::Runtime { command } => {
            let live_slot = shenko_update::slots::resolve_live_slot(&data_dir)?
                .unwrap_or_else(|| data_dir.clone());
            let db_path = live_slot.join(shenko_update::SLOT_DB_FILENAME);
            anyhow::ensure!(db_path.is_file(), "no existing subject store in data directory");
            let store = open_installation_store(&data_dir)?;
            let agent_id = store.get_existing_agent_id()?
                .ok_or_else(|| anyhow::anyhow!("no initialized subject"))?;
            let record = match command {
                RuntimeCommand::Pause { request_id } => {
                    let id = request_id.unwrap_or_default();
                    // Publish the caller's stable key even when commit outcome is
                    // uncertain; status reads it without replaying a request.
                    eprintln!("subject boundary request: {id}");
                    store.request_subject_quiesce(agent_id, id)?
                }
                RuntimeCommand::Status { request_id } => store.subject_quiesce(request_id)?
                    .ok_or_else(|| anyhow::anyhow!("quiesce request not found"))?,
                RuntimeCommand::Resume { request_id } => store.resume_subject_quiesce(agent_id, request_id)?,
            };
            println!("{}", serde_json::to_string_pretty(&record)?);
        }
        Command::Update { command } => {
            update_control::run_cli(command.into(), data_dir.clone()).await?;
        }
        Command::Root { command } => {
            root_command(&data_dir, command)?;
        }
        Command::Version => {
            let model = shenko_seed::ModelProfile::from_env();
            println!("Shenko（深刻）0.1.0  SPEC v0.6.2");
            println!("Model: {}", model.model.as_deref().unwrap_or("not_connected"));
            println!("Inference capacity: {:?}", model.capacity);
        }

        Command::Check {
            retained_objects,
            gc_objects,
            reconcile_qq_unknown,
            archive_unwired_inbox,
            channels_config,
            wired_source,
        } => {
            if retained_objects {
                // The pointer only chooses the physical database to audit. Its
                // path is reported; this does not assert active authority or
                // coverage of the initial, historical or staged sibling slots.
                let selected = shenko_update::slots::resolve_live_slot(&data_dir)?
                    .unwrap_or_else(|| data_dir.clone());
                let report = shenko_store::Store::inspect_retained_objects(
                    &selected.join(shenko_update::SLOT_DB_FILENAME),
                    &data_dir.join("cas"),
                    shenko_store::RetentionLimits::default(),
                )?;
                println!("{}", serde_json::to_string_pretty(&report)?);
                anyhow::ensure!(report.complete,
                    "Store retention audit is incomplete; the report retains its gaps");
                return Ok(());
            }
            if gc_objects {
                let store = open_installation_store(&data_dir)?;
                let report = store.reclaim_retired_objects(&shenko_store::ObjectGcPolicy::default())?;
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(());
            }
            if reconcile_qq_unknown {
                let report = reconcile_qq_unknown_cli(&data_dir)?;
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(());
            }
            if archive_unwired_inbox {
                let report = archive_unwired_inbox_cli(&data_dir, channels_config, wired_source)?;
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(());
            }
            info!(data_dir=%data_dir.display(), "check");
            let bootstrap = shenko_seed::Bootstrap::new(shenko_seed::SeedConfig {
                data_dir: data_dir.clone(),
                ..Default::default()
            });
            bootstrap.validate_target()?;
            let store = open_installation_store(&data_dir)?;
            println!(
                "Store: OK (SQLite {}, WAL={}, FTS5={})",
                store.capabilities.sqlite_version,
                store.capabilities.wal_mode,
                store.capabilities.fts5_available,
            );
            let subject = match store.get_existing_agent_id()? {
                Some(_) => shenko_seed::BootstrapSubjectState::ExistingGenesis,
                None => shenko_seed::BootstrapSubjectState::PendingGenesis,
            };
            let installation_id = store.installation_id_for_home()?;
            let prepared = bootstrap.prepare_with_recovery(installation_id, &store.cas)?;
            prepared.record_local_provisioning(&store)?;
            println!("Home manifest: {}", prepared.manifest_path.display());
            println!("Home: {}", serde_json::to_string_pretty(&prepared.manifest)?);
            for recovery in &prepared.recovered {
                println!("Recovered: {recovery}");
            }
            for failure in &prepared.recovery_failures {
                println!("Recovery failure: {:?}: {}", failure.kind, failure.detail);
            }
            let owner_grant = store.get_bootstrap_owner_grant(installation_id)?;
            let view = bootstrap.view(
                installation_id,
                subject,
                shenko_seed::ModelProfile::from_env(),
                owner_grant,
            );
            println!("Bootstrap: {}", serde_json::to_string_pretty(&view)?);
            drop(prepared);
            println!("OK");
        }

        Command::Identity {
            set_name,
            set_soul,
            set_personality,
            restore,
            expected_revision,
            history,
        } => {
            let store = open_installation_store(&data_dir)?;
            let agent_id = store
                .get_existing_agent_id()?
                .ok_or_else(|| anyhow::anyhow!("no instance yet; run `shenko start` first"))?;
            let mut current = store
                .latest_identity(agent_id)?
                .ok_or_else(|| anyhow::anyhow!("identity not initialized"))?;
            let changes = [
                set_name.map(IdentityChange::Name),
                set_soul.map(IdentityChange::Soul),
                set_personality.map(IdentityChange::Personality),
            ];
            let changes: Vec<_> = changes.into_iter().flatten().collect();
            if let Some(target_revision) = restore {
                let expected = expected_revision.ok_or_else(|| {
                    anyhow::anyhow!(
                        "restoring requires --expected-revision from the profile you read"
                    )
                })?;
                anyhow::ensure!(
                    current.revision == expected,
                    "IDENTITY_REVISION_CONFLICT: expected {expected}, actual {}",
                    current.revision
                );
                let target = store
                    .identity_at_revision(agent_id, target_revision)?
                    .ok_or_else(|| {
                        anyhow::anyhow!("identity revision {target_revision} does not exist")
                    })?;
                let provenance = IdentityProvenance {
                    trigger_channels: vec!["operator-cli".into()],
                    trigger_event_ids: Vec::new(),
                    restored_from_revision: Some(target_revision),
                };
                if let Some(next) = shenko_identity::DefaultIdentityPolicy::restore_to(
                    &current,
                    &target,
                    IdentitySource::Operator,
                    Some(provenance),
                ) {
                    store.append_identity(&next, expected)?;
                    current = next;
                }
            } else if !changes.is_empty() {
                let expected = expected_revision.ok_or_else(|| {
                    anyhow::anyhow!(
                        "editing requires --expected-revision from the profile you read"
                    )
                })?;
                anyhow::ensure!(
                    current.revision == expected,
                    "IDENTITY_REVISION_CONFLICT: expected {expected}, actual {}",
                    current.revision
                );
                // An over-long edit is refused with a reason: it is never
                // silently truncated, so the operator sees what did not fit.
                for change in &changes {
                    identity_service
                        .check_change(change)
                        .map_err(|rejection| anyhow::anyhow!("IDENTITY_EDIT_REJECTED: {rejection}"))?;
                }
                if let Some(mut next) =
                    identity_service.revise(&current, &changes, IdentitySource::Operator)
                {
                    next.provenance = Some(IdentityProvenance {
                        trigger_channels: vec!["operator-cli".into()],
                        trigger_event_ids: Vec::new(),
                        restored_from_revision: None,
                    });
                    store.append_identity(&next, expected)?;
                    current = next;
                }
            }
            let shown = if history {
                store.identity_history(agent_id)?
            } else {
                vec![current]
            };
            for profile in shown {
                println!("{}", serde_json::to_string_pretty(&profile)?);
            }
        }

        Command::Start {
            port, pause_at_start, name, napcat, napcat_account, napcat_access_token, napcat_admin_qq,
            napcat_file_root, napcat_file_host, napcat_cli_url, channels_config, ssh_targets,
            encounter_lan,
        } => {
            runtime_start::start(
                supervisor, identity_context, identity_service, state, data_dir,
                runtime_start::StartConfig {
                    port, pause_at_start, name, ssh_targets,
                    channels: runtime_channels::ChannelConfig {
                        napcat: runtime_napcat::NapCatOptions { napcat, napcat_account, napcat_access_token, napcat_admin_qq, napcat_file_root, napcat_file_host, napcat_cli_url },
                        channels_config,
                        encounter_lan: encounter_lan.0,
                    },
                },
            ).await?;
        }
    }
    Ok(())
}

struct ContactBindArgs {
    display_name: String,
    provider: String,
    account: String,
    tenant: String,
    user_id: String,
    relation: Option<String>,
    person_id: Option<shenko_types::ids::EntityId>,
    grant_admin: bool,
    granted_by: Option<String>,
    reason: Option<String>,
}

fn bind_contact(
    store: &shenko_store::Store,
    agent_id: shenko_types::ids::EntityId,
    args: ContactBindArgs,
) -> Result<serde_json::Value> {
    use shenko_types::contacts::*;

    let display_name = args.display_name.trim().to_owned();
    let provider = args.provider.trim().to_owned();
    let account = args.account.trim().to_owned();
    let tenant = args.tenant.trim().to_owned();
    let user_id = args.user_id.trim().to_owned();
    anyhow::ensure!(!display_name.is_empty(), "--display-name must not be empty");
    anyhow::ensure!(
        !provider.is_empty() && !account.is_empty() && !user_id.is_empty(),
        "--provider, --account and --user-id must not be empty"
    );

    let platform_account = PlatformAccount {
        provider: provider.clone(),
        account,
        tenant,
        platform_user_id: user_id,
    };
    let person_id = match args.person_id {
        Some(existing) => store.resolve_person(agent_id, existing)?,
        None => {
            let existing = store.person_by_platform_account(agent_id, &platform_account)?;
            existing
                .first()
                .map(|view| view.person_id)
                .unwrap_or_else(shenko_types::ids::EntityId::new)
        }
    };
    let provenance = Provenance {
        source: ClaimSource::Operator,
        evidence_ref: Some("cli:contacts-bind".to_owned()),
        observed_at_ms: None,
    };
    let scope = ClaimScope {
        kind: ClaimScopeKind::Operator,
        reference: Some(provider.clone()),
    };

    let profile_receipt = store.admit_person_claim(
        agent_id,
        &PersonClaimInput {
            person_id,
            kind: PersonClaimKind::Profile,
            claim_key: "profile".to_owned(),
            payload: serde_json::json!({ "display_name": display_name }),
            provenance: provenance.clone(),
            confidence: Confidence::verified(),
            state: PersonClaimState::Confirmed,
            scope: scope.clone(),
            slot_id: None,
        },
    )?;
    let account_receipt = store.admit_person_claim(
        agent_id,
        &PersonClaimInput {
            person_id,
            kind: PersonClaimKind::PlatformAccount,
            claim_key: platform_account.key(),
            payload: serde_json::to_value(&platform_account)?,
            provenance: provenance.clone(),
            confidence: Confidence::verified(),
            state: PersonClaimState::Confirmed,
            scope: scope.clone(),
            slot_id: None,
        },
    )?;
    let relation_receipt = if let Some(rel) = args
        .relation
        .as_deref()
        .map(str::trim)
        .filter(|rel| !rel.is_empty())
    {
        Some(store.admit_person_claim(
            agent_id,
            &PersonClaimInput {
                person_id,
                kind: PersonClaimKind::Relationship,
                claim_key: format!("relationship|{rel}"),
                payload: serde_json::json!({ "relation": rel, "note": serde_json::Value::Null }),
                provenance,
                confidence: Confidence::verified(),
                state: PersonClaimState::Confirmed,
                scope,
                slot_id: Some(person_slot_id(
                    agent_id,
                    PersonClaimKind::Relationship,
                    person_id,
                    rel,
                )),
            },
        )?)
    } else {
        None
    };

    let admin_facts = if args.grant_admin {
        let granted_by = args
            .granted_by
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("operator")
            .to_owned();
        let account_admin = store.set_admin_fact(
            agent_id,
            &AdminFactInput {
                subject_kind: AdminSubjectKind::PlatformAccount,
                subject_key: platform_account.key(),
                granted: true,
                granted_by: granted_by.clone(),
                reason: args.reason.clone(),
            },
        )?;
        let person_admin = store.set_admin_fact(
            agent_id,
            &AdminFactInput {
                subject_kind: AdminSubjectKind::Person,
                subject_key: person_id.to_string(),
                granted: true,
                granted_by,
                reason: args.reason,
            },
        )?;
        Some(serde_json::json!({
            "platform_account": account_admin,
            "person": person_admin,
        }))
    } else {
        None
    };

    Ok(serde_json::json!({
        "person_id": person_id,
        "platform_account": platform_account,
        "profile_receipt": profile_receipt,
        "account_receipt": account_receipt,
        "relation_receipt": relation_receipt,
        "admin_facts": admin_facts,
    }))
}

fn parse_platform_account(arg: &str) -> Result<shenko_types::contacts::PlatformAccount> {
    let usage = "platform accounts use provider:account:tenant:platform_user_id \
                 (empty tenant: provider:account::user)";
    let (provider, rest) = arg.split_once(':').ok_or_else(|| anyhow::anyhow!(usage))?;
    let (middle, platform_user_id) = rest
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!(usage))?;
    let (account, tenant) = middle
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!(usage))?;
    anyhow::ensure!(
        !provider.is_empty() && !account.is_empty() && !platform_user_id.is_empty(),
        "provider, account and platform_user_id must not be empty"
    );
    Ok(shenko_types::contacts::PlatformAccount {
        provider: provider.to_owned(),
        account: account.to_owned(),
        tenant: tenant.to_owned(),
        platform_user_id: platform_user_id.to_owned(),
    })
}

fn admin_input(
    person: Option<shenko_types::ids::EntityId>,
    platform_account: Option<String>,
    granted: bool,
    granted_by: String,
    reason: Option<String>,
) -> Result<shenko_types::contacts::AdminFactInput> {
    use shenko_types::contacts::AdminSubjectKind;
    let (subject_kind, subject_key) = match (person, platform_account) {
        (Some(person), None) => (AdminSubjectKind::Person, person.to_string()),
        (None, Some(account)) => {
            (AdminSubjectKind::PlatformAccount, parse_platform_account(&account)?.key())
        }
        _ => anyhow::bail!("give exactly one of --person or --platform-account"),
    };
    Ok(shenko_types::contacts::AdminFactInput {
        subject_kind,
        subject_key,
        granted,
        granted_by,
        reason,
    })
}

#[cfg(test)]
mod contact_bind_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn parse_platform_account_handles_colons_and_contacts_bind_projects_verified_identity() {
        // Colon inside account_scope (e.g. `qq:1904023836`) parses cleanly.
        let parsed = parse_platform_account("qq-official:qq:1904023836::UID_LINQING").unwrap();
        assert_eq!(parsed.provider, "qq-official");
        assert_eq!(parsed.account, "qq:1904023836");
        assert_eq!(parsed.tenant, "");
        assert_eq!(parsed.platform_user_id, "UID_LINQING");

        let with_tenant = parse_platform_account("feishu:feishu:cli_x:t1:ou_9").unwrap();
        assert_eq!(with_tenant.account, "feishu:cli_x");
        assert_eq!(with_tenant.tenant, "t1");
        assert_eq!(with_tenant.platform_user_id, "ou_9");
        assert!(parse_platform_account("too:few:parts").is_err());

        // End-to-end: contacts bind -> staged_message_text_for_agent shows verified owner+admin badge,
        // while an unconfirmed candidate claim never receives a verified badge.
        let dir = std::env::temp_dir().join(format!(
            "shenko-contacts-bind-{}",
            shenko_types::ids::EntityId::new()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = shenko_store::Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap();
        let agent_id = shenko_types::ids::EntityId::new();

        let first = bind_contact(
            &store,
            agent_id,
            ContactBindArgs {
                display_name: "林青".into(),
                provider: "qq-official".into(),
                account: "qq:90001".into(),
                tenant: String::new(),
                user_id: "UID_LINQING".into(),
                relation: Some("owner".into()),
                person_id: None,
                grant_admin: true,
                granted_by: Some("owner-cli".into()),
                reason: Some("owner account".into()),
            },
        )
        .unwrap();
        let second = bind_contact(
            &store,
            agent_id,
            ContactBindArgs {
                display_name: "林青".into(),
                provider: "qq-official".into(),
                account: "qq:90001".into(),
                tenant: String::new(),
                user_id: "UID_LINQING".into(),
                relation: Some("owner".into()),
                person_id: None,
                grant_admin: true,
                granted_by: Some("owner-cli".into()),
                reason: Some("owner account".into()),
            },
        )
        .unwrap();
        assert_eq!(first["person_id"], second["person_id"]);

        // Candidate (model-inferred) person must NOT be rendered as verified.
        let candidate_id = shenko_types::ids::EntityId::new();
        let candidate_acct = shenko_types::contacts::PlatformAccount {
            provider: "qq-official".into(),
            account: "qq:90001".into(),
            tenant: String::new(),
            platform_user_id: "UID_ZHOUMING".into(),
        };
        let inferred_prov = shenko_types::contacts::Provenance {
            source: shenko_types::contacts::ClaimSource::ModelInference {
                model: "test".into(),
                revision: None,
            },
            evidence_ref: None,
            observed_at_ms: None,
        };
        store
            .admit_person_claim(
                agent_id,
                &shenko_types::contacts::PersonClaimInput {
                    person_id: candidate_id,
                    kind: shenko_types::contacts::PersonClaimKind::Profile,
                    claim_key: "profile".into(),
                    payload: serde_json::json!({ "display_name": "周明" }),
                    provenance: inferred_prov.clone(),
                    confidence: shenko_types::contacts::Confidence::inferred(None),
                    state: shenko_types::contacts::PersonClaimState::Active,
                    scope: shenko_types::contacts::ClaimScope::private(),
                    slot_id: None,
                },
            )
            .unwrap();
        store
            .admit_person_claim(
                agent_id,
                &shenko_types::contacts::PersonClaimInput {
                    person_id: candidate_id,
                    kind: shenko_types::contacts::PersonClaimKind::PlatformAccount,
                    claim_key: candidate_acct.key(),
                    payload: serde_json::to_value(&candidate_acct).unwrap(),
                    provenance: inferred_prov,
                    confidence: shenko_types::contacts::Confidence::inferred(None),
                    state: shenko_types::contacts::PersonClaimState::Candidate,
                    scope: shenko_types::contacts::ClaimScope::private(),
                    slot_id: None,
                },
            )
            .unwrap();

        let config = Arc::new(shenko_channel_adapters::qq_official::QqOfficialConfig::new(
            "90001", "secret",
        ));
        let api = shenko_channel_adapters::qq_official::api::QqOfficialApi::new(
            Arc::clone(&config),
            shenko_channel_adapters::PlatformHttp::new().unwrap(),
        );
        let plugin = Arc::new(
            shenko_channel_adapters::qq_official::QqOfficialChannel::new(
                config,
                api,
                shenko_channel_adapters::HealthState::disabled("qq-official", "qq:90001", "test"),
                shenko_channel_adapters::ReplyContextCache::new(
                    16,
                    std::time::Duration::from_secs(3600),
                ),
                Arc::new(
                    shenko_channel_adapters::AdapterIngress::in_memory("qq-official", "qq:90001")
                        .unwrap(),
                ),
            ),
        );
        let mut registry = shenko_types::channel::ChannelRegistry::new();
        registry.register(plugin).unwrap();

        let owner_raw = serde_json::json!({
            "t": "GROUP_MESSAGE_CREATE",
            "d": {
                "id": "m-owner",
                "group_openid": "GROUP_DEMO",
                "content": "大家晚上好",
                "author": { "member_openid": "UID_LINQING", "username": "小号255" }
            }
        });
        let owner_staged = shenko_subject::staged_message_text_for_agent(
            &store,
            agent_id,
            &owner_raw,
            "qqofficial",
            &registry,
        );
        assert!(
            owner_staged.contains("小号255（ID UID_LINQING）【已核实：林青（owner），管理员】 · 群里普通发言，没有 @ 你"),
            "{owner_staged}"
        );

        let peer_raw = serde_json::json!({
            "t": "GROUP_MESSAGE_CREATE",
            "d": {
                "id": "m-peer",
                "group_openid": "GROUP_DEMO",
                "content": "大家好",
                "author": { "member_openid": "UID_ZHOUMING", "username": "周明" }
            }
        });
        let peer_staged = shenko_subject::staged_message_text_for_agent(
            &store,
            agent_id,
            &peer_raw,
            "qqofficial",
            &registry,
        );
        assert!(!peer_staged.contains("【已核实"), "{peer_staged}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
