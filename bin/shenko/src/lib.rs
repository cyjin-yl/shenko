//! Shared Shenko runtime and owned host entrypoints.
//! CLI and embedded hosts execute this same composed implementation.
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

pub mod node_sync;
pub mod obelisk;
pub mod cli;
mod cli_browser;
mod cli_channels;
mod cli_dispatch;
mod maintenance;
mod cli_root;
mod cli_tools;
mod compat;
#[cfg(feature = "compat-mcp")]
mod plugins;
#[cfg(feature = "compat-poppy")]
mod poppy;
mod context_policy;
mod continuity_plugins;
mod installed_observers;
mod cognitive_documents;
mod policy_config;
mod disk_room;
mod document;
mod document_runtime;
mod inference_runtime;
mod runtime_adapters;
mod runtime_authority;
mod runtime_bootstrap;
mod runtime_branches;
mod runtime_channels;
mod runtime_cognition;
mod runtime_encounter;
#[cfg(test)]
mod runtime_perception;
mod runtime_consumers;
mod runtime_inference;
mod runtime_hygiene_plugins;
mod runtime_host;
mod runtime_lifecycle;
mod runtime_model_health;
mod runtime_napcat;
mod runtime_owner;
mod runtime_plugins;
pub mod plugin_root;
mod capability_growth;
mod outbound_image;
mod runtime_publications;
mod runtime_sessions;
mod runtime_start;
mod runtime_subject;
mod tool_install;
mod update_control;
mod update_runtime;
mod version_service;
pub mod workspace_tools;

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Offline revision of one existing document. Read the reviewed replacement as JSON on stdin.
    Maintenance {
        #[arg(long)]
        path: String,
        #[arg(long)]
        reason: String,
        /// Explicitly finish this interrupted maintenance operation and release its fence.
        #[arg(long)]
        resume: Option<shenko_types::ids::EntityId>,
    },
    /// Resume an immutable, installation-owned process handoff request.
    #[command(hide = true)]
    CompleteUpdate { request: PathBuf, digest: String },
    /// Print the configured public SSH identity without opening a signer or connecting.
    SshPublicIdentity {
        #[arg(long)]
        installation: PathBuf,
        #[arg(long)]
        target: String,
    },
    /// Start Shenko agent with UI and continuous thought loop
    #[command(group(clap::ArgGroup::new("napcat_ingress")
        .args(["napcat", "napcat_cli_url"])
        .multiple(true)))]
    Start {
        #[arg(long, default_value = "7860")]
        port: u16,
        /// Pause at a durable clean boundary before starting consumers.
        /// Receive input through the UI, then continue with `runtime resume`
        /// and this stable request UUID. An unresolved step cannot be skipped.
        #[arg(long)]
        pause_at_start: Option<shenko_types::ids::EntityId>,
        /// Instance name given by the user. Omit it to let the agent name
        /// itself. Existing instances are edited with an explicit revision CAS.
        #[arg(long)]
        name: Option<String>,
        /// NapCat WebSocket URL (e.g. ws://127.0.0.1:3001)
        #[arg(long, env = "NAPCAT_WS_URL")]
        napcat: Option<String>,
        /// Account bound to the persistent ingress database (not an admin grant).
        #[arg(long, env = "NAPCAT_BOT_QQ", requires = "napcat_ingress")]
        napcat_account: Option<u64>,
        /// Transport token of the NapCat endpoint. Sensitive: it is sent as
        /// an Authorization header and never appears in URLs, logs, receipts
        /// or bindings. It proves nothing about who may talk to the agent.
        #[arg(long, env = "NAPCAT_ACCESS_TOKEN", requires = "napcat")]
        napcat_access_token: Option<String>,
        /// Owner-set administrator QQ accounts (repeat the flag or use a
        /// comma-separated NAPCAT_ADMIN_QQ). Administration is a separate
        /// owner-set fact; it is never derived from a group role, the
        /// transport token or familiarity.
        #[arg(long = "napcat-admin", env = "NAPCAT_ADMIN_QQ", value_delimiter = ',', requires = "napcat")]
        napcat_admin_qq: Vec<u64>,
        /// Media root on the NapCat host that holds the attachment files the
        /// platform reports. Locators resolve inside it and nowhere else.
        #[arg(long, env = "NAPCAT_FILE_ROOT", requires = "napcat")]
        napcat_file_root: Option<std::path::PathBuf>,
        /// Name of the host that owns the attachment bytes. Defaults to
        /// `local`; a remote NapCat host must name itself so a locator is
        /// never mistaken for a local path.
        #[arg(long, env = "NAPCAT_FILE_HOST", requires = "napcat")]
        napcat_file_host: Option<String>,
        /// Poll an external napcat-cli daemon's event feed as an additional
        /// source of the same QQ channel: shared ingress spool, shared dedup,
        /// one plugin personality. Requires --napcat-account.
        #[arg(long, env = "NAPCAT_CLI_URL", requires = "napcat_account")]
        napcat_cli_url: Option<String>,
        /// JSON file naming the additional channel connectors this runtime
        /// installs: official QQ (`qq_official`), WeChat iLink (`ilink`) and
        /// Feishu/Lark (`feishu`). A platform absent from the file is not
        /// registered, not advertised in the reply grammar and never
        /// contacted. Credentials come from the file's own fields and never
        /// appear in logs, facts or receipts.
        #[arg(long, env = "SHENKO_CHANNELS_CONFIG")]
        channels_config: Option<PathBuf>,
        /// Explicit native SSH target installation; no ambient identity discovery.
        #[arg(long, env = "SHENKO_SSH_TARGETS")]
        ssh_targets: Option<PathBuf>,
        /// Listen for signed Shenko cards on the LAN multicast group on this
        /// port, or `off`. Listen-only: this runtime sends no card; joining
        /// the group makes the host emit IGMP membership reports on the link.
        #[arg(long, env = "SHENKO_ENCOUNTER_LAN",
            default_value_t = EncounterLan(Some(shenko_encounter::LAN_PORT)))]
        encounter_lan: EncounterLan,
    },
    /// Show or edit the instance's name, soul and personality.
    /// Every edit is a new revision of the same agent; history is kept.
    Identity {
        #[arg(long)]
        set_name: Option<String>,
        #[arg(long)]
        set_soul: Option<String>,
        #[arg(long)]
        set_personality: Option<String>,
        /// Restore name, soul and personality from an earlier revision number.
        #[arg(long, conflicts_with_all = ["set_name", "set_soul", "set_personality"])]
        restore: Option<u64>,
        /// Revision read by the editor; required for any mutation.
        #[arg(long)]
        expected_revision: Option<u64>,
        /// Print every revision, oldest first
        #[arg(long)]
        history: bool,
    },
    /// Handle a unified Node role/installation request from stdin.
    Node,
    /// Model-independent cognition and installation-package replication.
    Sync {
        #[command(subcommand)]
        command: node_sync::SyncCommand,
    },
    /// Inspect or request a subject-only boundary; this does not activate a candidate.
    Runtime {
        #[command(subcommand)]
        command: cli::RuntimeCommand,
    },
    /// Manage native workspace profiles and named WASM tool packages.
    /// Artifacts are real upstream WASI binaries; declared targets with no
    /// verified artifact are reported unresolved, never faked.
    Tool {
        #[command(subcommand)]
        command: cli::ToolCommand,
    },
    /// Show what this installation actually offers right now.
    ///
    /// The runtime installs its real native definitions and answers from the
    /// live registry, so the printed providers, capabilities, effect contracts
    /// and hook contracts are the ones this process would use.
    Capabilities,
    /// Tool plugins: packages with their own process that add named tools.
    /// Installing never starts anything; an enabled plugin runs as an ordinary
    /// host process that the egress policy does not confine.
    #[cfg(feature = "compat-mcp")]
    Plugin {
        #[command(subcommand)]
        command: cli::PluginCommand,
    },
    /// Optional third-party ecosystem adapters — MCP and Agent Skills are two
    /// separate plugins. Neither ships a vendor service, Skill, dependency or
    /// account grant, and neither is enabled by installing it.
    Compat {
        #[command(subcommand)]
        command: cli::CompatCommand,
    },
    /// Optional external harness history archives and Obelisk research queries.
    History {
        #[command(subcommand)]
        command: obelisk::HistoryCommand,
    },
    /// Inspect and manage the installed context strategies.
    Context {
        #[command(subcommand)]
        command: cli::ContextCommand,
    },
    /// Owner-set admin facts. Admin is a human decision only:
    /// it never follows familiarity, group status, platform roles or
    /// voiceprints, and ordinary users can talk without one.
    Admin {
        #[command(subcommand)]
        command: cli::AdminCommand,
    },
    /// Contact/person directory. Local owner path to
    /// inspect people and import the owner's own Life identity material;
    /// the running subject reaches the same store through the
    /// person.directory native child.
    Contacts {
        #[command(subcommand)]
        command: cli::ContactsCommand,
    },
    /// Read-only diagnostics for configured IM channels (`qq_official`,
    /// `ilink`, `feishu`, and NapCat). Never sends messages or logs secrets.
    Channels {
        #[command(subcommand)]
        command: cli::ChannelsCommand,
    },
    /// Validate configuration, or audit an existing Store's retained objects.
    Check {
        /// Read one existing database and its CAS without opening a writer or
        /// preparing home state. Print a bounded retention report, not a GC plan.
        #[arg(long)]
        retained_objects: bool,
        /// Retire old terminal input plans and release only their unreferenced
        /// root objects under the Store's bounded CAS fence.
        #[arg(long)]
        gc_objects: bool,
        /// Deterministically re-evaluate historical `Reconciling / Unknown`
        /// `qq-official` publication receipts under current refusal rules.
        #[arg(
            long,
            conflicts_with_all = ["retained_objects", "gc_objects", "archive_unwired_inbox"]
        )]
        reconcile_qq_unknown: bool,
        /// Archive pending inbox backlog from unwired external channel adapters
        /// without deleting originals or fabricating replies. Requires
        /// `--channels-config` and/or `--wired-source` to name active channels.
        #[arg(
            long,
            conflicts_with_all = ["retained_objects", "gc_objects", "reconcile_qq_unknown"]
        )]
        archive_unwired_inbox: bool,
        /// Channel adapter config file naming wired external channels for
        /// `--archive-unwired-inbox`. Ignored by other `check` modes so having
        /// `SHENKO_CHANNELS_CONFIG` set in the environment never blocks `check`.
        #[arg(long, env = "SHENKO_CHANNELS_CONFIG")]
        channels_config: Option<PathBuf>,
        /// Explicitly mark an external channel inbox source as wired for
        /// `--archive-unwired-inbox` (repeatable, e.g. `--wired-source qqofficial`).
        #[arg(long, requires = "archive_unwired_inbox")]
        wired_source: Vec<String>,
    },
    /// Print version info
    Version,
    /// Drive the native browser provider directly (native proof / diagnostics):
    /// read a JSON batch of steps from `--file` (or stdin) and print one JSON
    /// result per step. Session handles returned by `session open` are valid
    /// across steps of one batch.
    Browser {
        /// JSON batch file (default: stdin)
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Software-generation activation. Build a candidate
    /// on a separate copy, smoke-launch it, swap through the durable
    /// selector, roll back while retaining new facts. Every step is
    /// deterministic and recoverable without a model.
    Update {
        #[command(subcommand)]
        command: cli::UpdateCli,
    },
    /// Cognitive root version chain. Capture, reinstate,
    /// inspect the owned versioned root.
    Root {
        #[command(subcommand)]
        command: cli::RootCli,
    },
}

/// The operator's encounter LAN setting: a UDP port to listen on, or `off`.
/// It controls listening only; the channel and its recorded encounters stay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncounterLan(pub Option<u16>);

impl std::str::FromStr for EncounterLan {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        if value == "off" {
            return Ok(Self(None));
        }
        match value.parse::<u16>() {
            Ok(port) if port > 0 => Ok(Self(Some(port))),
            _ => Err(format!("expected `off` or a UDP port from 1 to 65535, got {value:?}")),
        }
    }
}

impl std::fmt::Display for EncounterLan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(port) => write!(f, "{port}"),
            None => f.write_str("off"),
        }
    }
}

/// Parse the process CLI and enter the same owned host used by embeddings.
pub fn run_cli() -> Result<()> {
    let cli = cli::Cli::parse();

    // The SDK logs full protocol messages, including private payment payloads,
    // at INFO/TRACE. Keep these events out even when a more specific --log
    // directive enables them. Our own bounded operation receipts remain the
    // source of protocol observations; filtering after formatting is too late.
    tracing_subscriber::registry()
        .with(EnvFilter::new(&cli.log))
        .with(tracing_subscriber::filter::filter_fn(|metadata| {
            metadata.target() != "rmcp" && !metadata.target().starts_with("rmcp::")
        }))
        .with(fmt::layer().with_writer(std::io::stderr).with_target(true).compact())
        .init();

    let data_dir = cli.data_dir.unwrap_or_else(|| {
        dirs_next::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("shenko")
    });

    run_owned(cli.command, data_dir)
}

/// Run one host while retaining exclusive installation ownership until every
/// active/retired Tokio runtime is joined. Handoff adopts the existing locked FD.
pub fn run_owned(command: Command, data_dir: PathBuf) -> Result<()> {
    if let Command::Maintenance { path, reason, resume } = command {
        return maintenance::run(&data_dir, path, reason, resume);
    }
    if let Some(output) = cli_dispatch::configured_ssh_public_identity_output(&command)? {
        println!("{output}");
        return Ok(());
    }
    // This guard outlives the Tokio runtime. In particular, cancellation of
    // an async task is not proof that a blocking/provider operation has ended.
    let (owner, data_dir) = if let Command::Start { napcat, napcat_cli_url, napcat_account, .. } = &command {
        runtime_napcat::configured_account(napcat.is_some() || napcat_cli_url.is_some(), *napcat_account)?;
        let bootstrap = shenko_seed::Bootstrap::new(shenko_seed::SeedConfig {
            data_dir: data_dir.clone(), ..Default::default()
        });
        // Reject an unrelated target before creating any owner or store file.
        bootstrap.validate_target()?;
        runtime_bootstrap::create_data_directory(&data_dir)?;
        let data_dir = data_dir.canonicalize()?;
        disk_room::wait_before_start(&data_dir);
        let owner = update_control::acquire_launch_owner(&data_dir)?;
        // Recheck after obtaining the guard: another starter may have finished
        // bootstrap between the initial read and lock acquisition.
        let bootstrap = shenko_seed::Bootstrap::new(shenko_seed::SeedConfig {
            data_dir: data_dir.clone(), ..Default::default()
        });
        bootstrap.validate_target()?;
        owner.verify_path(&data_dir)?;
        // The parsed command holds these now, and the hand-over helper gets
        // them from there. No other child process may inherit a channel secret.
        // SAFETY: this runs on the launching thread before any runtime exists.
        for name in ["NAPCAT_ACCESS_TOKEN", "NAPCAT_WS_URL", "NAPCAT_CLI_URL"] {
            unsafe { std::env::remove_var(name) };
        }
        (Some(owner), data_dir)
    } else {
        (None, data_dir)
    };
    // This observer survives incarnation cleanup and the synchronous gaps
    // between runtimes. Declared after `owner`, its RAII cleanup also retains
    // installation ownership on errors and unwinding.
    let mut host = runtime_host::RuntimeHost::new(matches!(&command, Command::Start { .. }))?;
    let mut command = command;
    let mut result = Ok(());
    loop {
        if host.stop.is_stopping() { break; }
        let mut restart = runtime_authority::restart_command(&command);
        let mut startup_pause_applied = false;
        let mut incarnation_started = false;
        let runtime = match tokio::runtime::Runtime::new() {
            Ok(runtime) => runtime,
            Err(error) => {
                result = runtime_host::with_cleanup(result, Err(error.into()), "create runtime");
                break;
            }
        };
        // This is the admission point for another incarnation. If stop won
        // during the retirement window, retain the previous result verbatim.
        if host.stop.is_stopping() { drop(runtime); break; }
        let current = runtime.block_on(runtime_lifecycle::run(
            command, data_dir.clone(), &mut startup_pause_applied,
            &mut incarnation_started, host.stop.clone(),
        ));
        result = match (current, result) {
            // The signal can arrive immediately after the admission check.
            // An early stop before recovered services/subject work began is
            // not evidence that the previous incarnation's failure recovered.
            (Ok(()), previous) if !incarnation_started && host.stop.is_stopping() => previous,
            (Err(error), Err(previous)) if !incarnation_started => {
                Err(error.context(format!("previous incarnation also required recovery: {previous:#}")))
            }
            (current, _) => current,
        };
        if startup_pause_applied {
            // The original request is now durable. Reconstruction reads its
            // current state, including a later explicit resume, instead of
            // replaying a one-time startup action after authority recovery.
            if let Some(Command::Start { pause_at_start, .. }) = &mut restart {
                *pause_at_start = None;
            }
        }
        let recovery = result.as_ref().err()
            .is_some_and(runtime_authority::requires_reconstruction);
        if recovery {
            // Original blocking calls may still finish and append E1. Their
            // canceled provider cannot admit another send, and the next
            // source binding fences every control write across incarnations.
            let retired = host.retire(runtime);
            let retirement_failed = retired.is_err();
            result = runtime_host::with_cleanup(result, retired, "retire runtime");
            if !retirement_failed && !host.stop.is_stopping() && let Some(next) = restart {
                let cause = result.as_ref().err().map(|error| format!("{error:#}")).unwrap_or_default();
                tracing::warn!(%cause, "reconstructing runtime from durable authority and branch facts");
                command = next;
                continue;
            }
        } else {
            drop(runtime);
        }
        break;
    }
    let result = host.finish(result);
    drop(host);
    drop(owner);
    result
}


#[cfg(test)]
mod recovery_integration_tests;
#[cfg(test)]
mod reply_directive_tests;
#[cfg(test)]
mod notice_ingress_tests;
