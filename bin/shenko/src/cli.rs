//! Process options and subordinate CLI command schemas.
//! The shared host command remains crate::Command for native embeddings.
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use crate::Command;

#[derive(Parser, Debug)]
#[command(
    name = "shenko",
    about = "Shenko（深刻）— personal agent framework",
    version = "0.1.0"
)]
pub(crate) struct Cli {
    #[arg(long, env = "SHENKO_DATA_DIR")]
    pub(crate) data_dir: Option<PathBuf>,
    #[arg(long, default_value = "info", env = "SHENKO_LOG")]
    pub(crate) log: String,
    #[command(subcommand)]
    pub(crate) command: Command,
}


#[derive(Subcommand, Debug)]
pub enum CompatCommand {
    /// Installed plugins, their enable state and the external units a previous
    /// import recorded. Reads only; never connects or imports anything.
    Status,
    /// Offer or withdraw one adapter unit. The two plugins are independent.
    Enable { unit_id: String },
    Disable { unit_id: String },
    /// External MCP connections, described by an operator-supplied file.
    #[cfg(feature = "compat-mcp")]
    Mcp {
        #[command(subcommand)]
        command: CompatMcpCommand,
    },
    /// Public Poppy company discovery; account access is separate.
    #[cfg(feature = "compat-poppy")]
    Poppy {
        #[command(subcommand)]
        command: CompatPoppyCommand,
    },
    /// Agent Skills source material, preserved exactly as selected.
    #[cfg(feature = "compat-skill")]
    Skill {
        #[command(subcommand)]
        command: CompatSkillCommand,
    },
}

#[cfg(feature = "compat-mcp")]
#[derive(Subcommand, Debug)]
pub enum PluginCommand {
    /// Install or update from a directory or a .tar.gz file. An update keeps
    /// the plugin enabled or disabled as it was, and keeps the version before it.
    Install {
        source: std::path::PathBuf,
        /// Also enable the plugin.
        #[arg(long)]
        enabled: bool,
    },
    Enable { id: String },
    Disable { id: String },
    /// Switch to the kept previous version.
    Rollback { id: String },
    /// Remove every version. The plugin's own data directory stays.
    Remove { id: String },
    List,
    /// Version, digest, process state, last error and last stderr lines.
    Status { id: String },
    /// Guide initial setup of a cognition plugin pack: install it and choose,
    /// edit/replace, or skip its cognition units. Interactive on a TTY when no
    /// selection flags are given; deterministic with flags.
    Bootstrap {
        /// Plugin directory or .tar.gz archive (defaults to the distribution's
        /// default cognition pack when omitted).
        #[arg(long)]
        source: Option<std::path::PathBuf>,
        /// Skip enabling this cognition pack (installs disabled so automatic
        /// first-run bootstrap will not re-enable it).
        #[arg(long)]
        skip: bool,
        /// Enable only these cognition unit IDs; all other units in the pack
        /// are disabled (repeatable).
        #[arg(long = "enable-unit")]
        enable_units: Vec<String>,
        /// Disable (skip) these cognition unit IDs while keeping the rest
        /// enabled (repeatable).
        #[arg(long = "disable-unit")]
        disable_units: Vec<String>,
        /// Replace one cognition unit with a custom Markdown file:
        /// `UNIT_ID=/path/to/custom.md` (repeatable).
        #[arg(long = "replace-unit")]
        replace_units: Vec<String>,
        /// Accept defaults without interactive prompts.
        #[arg(long)]
        non_interactive: bool,
    },
}

#[cfg(feature = "compat-poppy")]
#[derive(Subcommand, Debug)]
pub enum CompatPoppyCommand {
    /// Read public discovery metadata as a diagnostic, without installing a
    /// service, sending credentials or creating a commerce workflow.
    Discover { origin: String },
    /// Initialize this node's private operator key and public identity URLs.
    Init {
        #[arg(long)] client_id: String,
        #[arg(long)] jwks_uri: String,
        #[arg(long)] profile_uri: String,
        #[arg(long, default_value = "Shenko")] client_name: String,
        #[arg(long)] redirect_uri: Vec<String>,
        /// Public declarations for installed opaque payment-instrument providers.
        #[arg(long)] payment_handlers_file: Option<PathBuf>,
    },
    /// Export public CIMD, JWKS and UCP documents; never private keys.
    Identity { #[arg(long)] public_dir: Option<PathBuf> },
    /// Update installed payment-provider declarations without replacing keys.
    ConfigurePayments { #[arg(long)] file: PathBuf },
    /// Discover a company and install its ordinary connection unit.
    Connect { origin: String, #[arg(long)] unit_id: String, #[arg(long)] enable: bool },
    /// List installed connections and their stable public identity bindings.
    Connections,
    /// Replace a connection's Session id while preserving company/user identity.
    NewSession { unit_id: String },
    /// Import a callback from an owner-private file; print only an opaque handle.
    Callback { #[arg(long)] unit_id: String, #[arg(long)] file: PathBuf },
    /// Import a payment instrument from an owner-private JSON file.
    Credential {
        #[arg(long)] reference: String,
        #[arg(long)] file: PathBuf,
        #[arg(long)] unit_id: String,
        #[arg(long)] checkout_observation: shenko_types::ids::EntityId,
        #[arg(long)] resource: Option<String>,
        /// Bind to an observed guest checkout without using an account grant.
        #[arg(long)] signed_out: bool,
    },
    /// Read the actual merchant MCP tool catalogue with signed-out Poppy identity.
    Probe { unit_id: String },
}

#[cfg(feature = "compat-mcp")]
#[derive(Subcommand, Debug)]
pub enum CompatMcpCommand {
    /// Record one endpoint as an ordinary unit. Does not start the server,
    /// read a credential or make a request.
    Import {
        /// JSON file: description, provenance_refs and a stdio or
        /// streamable_http connection. Credentials are environment-variable
        /// names, never values.
        file: PathBuf,
        /// Unit identity to install under, e.g. `mcp.example-search`.
        #[arg(long)]
        unit_id: String,
        /// Offer the connection to the subject after importing it.
        #[arg(long)]
        enabled: bool,
    },
}

#[cfg(feature = "compat-skill")]
#[derive(Subcommand, Debug)]
pub enum CompatSkillCommand {
    /// Copy one directory of Skill material into the installation. Symbolic
    /// links are refused; the original files and executable bits are kept.
    Import {
        root: PathBuf,
        #[arg(long)]
        unit_id: String,
        #[arg(long)]
        enabled: bool,
    },
    /// List the original members, or print one member's exact bytes.
    Read {
        unit_id: String,
        #[arg(long)]
        revision: String,
        /// Exact retained artifact digest. Required if a revision is ambiguous.
        #[arg(long)]
        artifact_digest: Option<String>,
        #[arg(long)]
        path: Option<String>,
        /// Byte offset with --path; member ordinal for a listing.
        #[arg(long, default_value_t = 0)]
        offset: u64,
        /// Return one bounded page (1..131072 bytes). Without this option,
        /// --path streams the complete remainder of the original file.
        #[arg(long)]
        limit: Option<u32>,
    },
}

#[derive(Subcommand, Debug)]
pub enum UpdateCli {
    /// Show the selector, the activation records and the slot inventory.
    Status,
    /// Build, copy, migrate and smoke a candidate generation.
    Prepare {
        /// The generation name the candidate becomes.
        #[arg(long)]
        generation: String,
        /// Build the candidate from this source directory.
        #[arg(long)]
        source_dir: Option<PathBuf>,
        /// Or accept an artifact that was built elsewhere.
        #[arg(long)]
        artifact: Option<PathBuf>,
        #[arg(long, default_value = "release")]
        profile: String,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        extra_args: Option<String>,
    },
    /// Swap the selector to a prepared activation. The one linearization
    /// point of a hand-over; the old generation's writers are fenced.
    Activate {
        #[arg(long)]
        activation: shenko_types::ids::EntityId,
        #[arg(long)]
        expected_selector_revision: u64,
    },
    /// Roll the control authority back; new facts of the rolled-back
    /// generation are imported into the old copy, never discarded.
    Rollback {
        #[arg(long)]
        activation: shenko_types::ids::EntityId,
        #[arg(long)]
        expected_selector_revision: u64,
    },
    /// Deterministic recovery. No model is required: it completes a committed
    /// publication, takes back an interrupted hand-over boundary when this
    /// process owns the installation, and reports what it found.
    Recover,
    /// Check the candidate slot's state without starting a subject loop.
    Smoke {
        /// Print the machine-readable report.
        #[arg(long)]
        json: bool,
    },
    /// append-node rollback: restore the subject's state root to a
    /// historical node. This appends a new node, never rewinding or
    /// truncating the chain. Distinct from `rollback` which switches the
    /// software generation.
    RootRollback {
        /// The canonical `blake3:<64 hex>` digest of the historical root
        /// node to restore.
        #[arg(long)]
        target_node: String,
        /// The chain head digest at selection time; omit for an empty chain.
        #[arg(long)]
        expected_head: Option<String>,
        /// Activation this rollback accompanies, if any.
        #[arg(long)]
        activation: Option<shenko_types::ids::EntityId>,
    },
}

impl From<UpdateCli> for shenko_update::cli::UpdateCommand {
    fn from(command: UpdateCli) -> Self {
        use shenko_update::cli::UpdateCommand as UpdateCommand;
        match command {
            UpdateCli::Status => UpdateCommand::Status,
            UpdateCli::Prepare {
                generation,
                source_dir,
                artifact,
                profile,
                target,
                extra_args,
            } => UpdateCommand::Prepare {
                generation,
                source_dir,
                artifact,
                profile,
                target,
                extra_args,
            },
            UpdateCli::Activate {
                activation,
                expected_selector_revision,
            } => UpdateCommand::Activate {
                activation,
                expected_selector_revision,
            },
            UpdateCli::Rollback {
                activation,
                expected_selector_revision,
            } => UpdateCommand::Rollback {
                activation,
                expected_selector_revision,
            },
            UpdateCli::Recover => UpdateCommand::Recover,
            UpdateCli::Smoke { json } => UpdateCommand::Smoke { json },
            UpdateCli::RootRollback {
                target_node,
                expected_head,
                activation,
            } => UpdateCommand::RootRollback {
                target_node,
                expected_head,
                activation,
            },
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum RootCli {
    /// Show the current cognitive root head.
    Head,
    /// Show the version chain (newest first).
    Chain {
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Show a specific root node by revision.
    Node {
        #[arg(long)]
        revision: u64,
    },
    /// Capture the current state into a new root node.
    Capture,
    /// Reinstate a historical root node.
    Reinstate {
        #[arg(long)]
        target_revision: u64,
    },
}

#[derive(Subcommand, Debug)]
pub enum ContextCommand {
    /// The installed context strategies and their installation record.
    Policy {
        #[command(subcommand)]
        command: ContextPolicyCommand,
    },
    /// The committed window chain of the subject scope.
    Windows {
        #[arg(long, default_value_t = 20)]
        limit: u64,
 },
}

#[derive(Subcommand, Debug)]
pub enum ContextPolicyCommand {
    /// Every strategy this product can install, its installation record and
    /// the order the runtime tries them in.
    List,
    /// Install a strategy if it is missing and enable it.
    Enable { id: String },
    /// Disable a strategy: the record stays, the strategy stops running.
    Disable { id: String },
    /// Replace a strategy's configuration at the same compiled identity. A
    /// running process installs the new configuration at its next observation.
    Config {
        id: String,
        /// The configuration document, as JSON.
        config: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum AdminCommand {
    /// Grant admin to a person or a platform account. The decision is a
    /// durable fact with the deciding human recorded on it.
    Grant {
        #[arg(long, conflicts_with = "platform_account")]
        person: Option<shenko_types::ids::EntityId>,
        /// provider:account:tenant:platform_user_id (empty tenant: a::b)
        #[arg(long, conflicts_with = "person")]
        platform_account: Option<String>,
        /// The human making this decision; recorded on the fact.
        #[arg(long)]
        granted_by: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Revoke a previously granted admin fact (owner only).
    Revoke {
        #[arg(long, conflicts_with = "platform_account")]
        person: Option<shenko_types::ids::EntityId>,
        #[arg(long, conflicts_with = "person")]
        platform_account: Option<String>,
        #[arg(long)]
        granted_by: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// List every admin fact of this instance.
    List,
}

#[derive(Subcommand, Debug)]
pub enum ContactsCommand {
    /// Import the owner's own Life identity material: the people catalog
    /// (catalog/people) and/or a voiceprint rank export. Only identifiers
    /// and statuses are read; encrypted batches, embeddings and audio are
    /// never touched, and unknown fields fail the import.
    LifeImport {
        /// Path of the local `life` checkout.
        #[arg(long)]
        life_dir: PathBuf,
        /// Optional JSON export of voiceprint rank records.
        #[arg(long)]
        ranks: Option<PathBuf>,
        /// Parse and report only; write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Read-only lookup of the local person directory.
    Lookup {
        #[arg(long, conflicts_with_all = ["platform_account", "alias"])]
        person: Option<shenko_types::ids::EntityId>,
        /// provider:account:tenant:platform_user_id (empty tenant: a::b; account may contain colons)
        #[arg(long, conflicts_with_all = ["person", "alias"])]
        platform_account: Option<String>,
        #[arg(long, conflicts_with_all = ["person", "platform_account"])]
        alias: Option<String>,
    },
    /// Bind a platform account to a confirmed person (and optionally grant
    /// admin) as an explicit owner-verified fact.
    Bind {
        /// Display name for the person profile.
        #[arg(long)]
        display_name: String,
        /// Channel provider id, e.g. `qq-official`, `qq`, `feishu`, `ilink`.
        #[arg(long)]
        provider: String,
        /// Channel account scope, e.g. `qq:1904023836`.
        #[arg(long)]
        account: String,
        /// Optional platform tenant namespace (empty when absent).
        #[arg(long, default_value = "")]
        tenant: String,
        /// Platform's stable user id (e.g. OpenID or QQ number).
        #[arg(long)]
        user_id: String,
        /// Optional confirmed relationship to the owner (e.g. `owner`).
        #[arg(long)]
        relation: Option<String>,
        /// Optional existing person id to attach this account to.
        #[arg(long)]
        person_id: Option<shenko_types::ids::EntityId>,
        /// Also record an explicit admin fact for this person and account.
        #[arg(long)]
        grant_admin: bool,
        /// Human actor recorded on the admin grant (defaults to `operator`).
        #[arg(long)]
        granted_by: Option<String>,
        /// Optional reason recorded on the admin grant.
        #[arg(long)]
        reason: Option<String>,
    },
}


#[derive(Subcommand, Debug)]
pub enum ToolCommand {
    /// List installed tool records and the honest status of every declared
    /// named target (toybox, gcc-wasm, git, gh, tea, ssh).
    List,
    /// Configure the installed native workspace tool combination.
    Profile {
        #[command(subcommand)]
        command: ToolProfileCommand,
    },
    /// Discover, attach, observe, answer and submit tasks to existing
    /// authorized tmux coding seats (Claude Code, OMP, etc.) with durable
    /// task binding, v2 writer leases and honest tmux_tui capability reporting.
    Seat {
        #[command(subcommand)]
        command: SeatCommand,
    },
    /// Install a real WASI artifact under a name. `--abi wasi_preview1`
    /// requires the module to actually import only wasi_snapshot_preview1 and
    /// export `_start`+`memory`; any other declared ABI is catalogued but not
    /// executable in this runtime.
    Install {
        /// Host path of the artifact (.wasm binary module).
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        name: String,
        #[arg(long)]
        version: String,
        /// wasi_preview1 | wasi_component | wasix | host_imports | other
        #[arg(long)]
        abi: String,
        /// Free-form entrypoint label (e.g. /tools/toybox); defaults to /tools/<name>.
        #[arg(long)]
        entrypoint: Option<String>,
        /// Upstream origin URI (informational provenance).
        #[arg(long)]
        source_uri: Option<String>,
        /// Upstream release tag (e.g. v76.0.0).
        #[arg(long)]
        source_release: Option<String>,
        /// e.g. "upstream_release" or "source_build:wasi-sdk-34.0".
        #[arg(long)]
        provenance: Option<String>,
        /// Expected blake3:<hex> digest; install aborts on mismatch.
        #[arg(long)]
        expected_digest: Option<String>,
        /// Upstream receipt digest (sha256) of the artifact. Provenance only:
        /// it never becomes the unit's identity.
        #[arg(long)]
        source_sha256: Option<String>,
        /// SPDX license identifier of the upstream project.
        #[arg(long)]
        license: Option<String>,
        /// Declare a guest filesystem path this package needs, as `PATH` for
        /// read-only use or `PATH:rw` when it writes. Repeatable. A
        /// declaration is a requirement, never a permission grant: the
        /// executor admits it against the mount closure it actually freezes.
        #[arg(long = "requires-fs")]
        requires_fs: Vec<String>,
        /// Declare an environment variable the package needs supplied per
        /// invocation. Repeatable.
        #[arg(long = "requires-env")]
        requires_env: Vec<String>,
        /// Declare a host facility: `clock`, `random`, `host_import:<module>`
        /// or `network:<host>:<port>[:connect,listen,accept]`. Repeatable.
        #[arg(long = "requires-host")]
        requires_host: Vec<String>,
    },
    /// Inspect a real artifact without installing it: the ABI and the imports
    /// are read from the module's actual bytes, never from its name.
    Inspect {
        /// Host path of the artifact (.wasm binary module).
        #[arg(long)]
        file: PathBuf,
    },
    /// Build a tool-set manifest from a port build receipt. The receipt's
    /// per-artifact sha256 digests become the manifest's upstream
    /// provenance; the manifest also pins each artifact's blake3 identity,
    /// which is the digest the installation binds.
    Manifest {
        /// The build receipt written by the port recipe.
        #[arg(long)]
        receipt: PathBuf,
        /// Directory holding the produced artifacts.
        #[arg(long)]
        artifacts: PathBuf,
        /// Set name, for example toybox-wasi.
        #[arg(long)]
        set: String,
        /// Upstream release, for example 0.8.15.
        #[arg(long)]
        version: String,
        /// Prefix of the installation names, for example toybox.
        #[arg(long)]
        name_prefix: String,
        /// SPDX license identifier of the upstream project.
        #[arg(long)]
        license: String,
        /// Path of the license text shipped with the port.
        #[arg(long)]
        license_file: String,
        /// Upstream project URL.
        #[arg(long)]
        source_uri: String,
        /// How the artifacts were obtained, for example
        /// source_build:wasi-sdk-34.0.
        #[arg(long)]
        provenance: String,
        /// Compatibility class of the artifacts (wasi_preview1, ...).
        #[arg(long)]
        abi: String,
        /// Write the manifest to this file instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Install every artifact of a tool-set manifest. Each artifact's
    /// receipt digest is re-verified against the file before it is admitted.
    InstallSet {
        /// The tool-set manifest.
        #[arg(long)]
        manifest: PathBuf,
        /// Directory holding the produced artifacts.
        #[arg(long)]
        artifacts: PathBuf,
        /// Declare a guest filesystem path every artifact of the set needs, as
        /// `PATH` (read-only) or `PATH:rw`. Repeatable.
        #[arg(long = "requires-fs")]
        requires_fs: Vec<String>,
        /// Declare an environment variable every artifact of the set needs
        /// supplied per invocation. Repeatable.
        #[arg(long = "requires-env")]
        requires_env: Vec<String>,
        /// Declare a host facility the set needs: `clock`, `random`,
        /// `host_import:<module>` or
        /// `network:<host>:<port>[:connect,listen,accept]`. Repeatable.
        #[arg(long = "requires-host")]
        requires_host: Vec<String>,
    },
    /// Environment generations: the locked package closure this installation
    /// executes. Preparation resolves and pins a closure; activation is the
    /// single linearization point that makes it current; rollback selects the
    /// previous generation without deleting a version, a generation or any
    /// other fact.
    Environment {
        #[command(subcommand)]
        command: ToolEnvironmentCommand,
    },
    /// Walk a metapackage's declared members, resolve each against installed
    /// units, check adoption via the content/attitude ledger, and return the
    /// membership standing of each. Pure read.
    Metapackage {
        /// The metapackage unit id.
        #[arg(long)]
        unit_id: String,
    },
    /// Walk a distribution's preinstalled macros, target-access expectations,
    /// and capability-provider defaults. Pure read: declarations are facts
    /// about the distribution version, not grants of local readiness.
    Distribution {
        /// The distribution unit id.
        #[arg(long)]
        unit_id: String,
    },
    /// Resolve one named capability-contract slot across the installed
    /// providers on this node. Pure read.
    Slot {
        /// The metapackage unit id.
        #[arg(long)]
        macro_id: String,
        /// The capability contract, e.g. `cap.taste.projection/1`.
        #[arg(long)]
        contract: String,
    },
    /// Execute an installed tool with real argv/env/stdio under the managed
    /// mounts. Exit code is reported exactly; tool names resolve against the
    /// installed registry only — host binaries are never substituted.
    Exec {
        /// name or name@version
        #[arg(long)]
        tool: String,
        /// Grant only read permissions on the admitted home/memory mounts.
        /// This is an actual guest capability restriction, not an effect label.
        #[arg(long)]
        read_only: bool,
        /// Guest argv after argv[0].
        #[arg(last = true)]
        args: Vec<String>,
        /// KEY=VALUE guest environment entries (repeatable).
        #[arg(long = "env")]
        env: Vec<String>,
        /// Explicit transport grant host:port[:connect|listen,accept] (repeatable).
        /// IPv6 literals use [address]:port; an omitted grant opens no sockets.
        #[arg(long = "network")]
        network: Vec<String>,
        /// Run deadline in seconds (1..=300), including compilation, mount setup and admitted socket waits.
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=300))]
        timeout_secs: u64,
        /// Host file whose bytes become guest stdin (default: empty).
        #[arg(long)]
        stdin_file: Option<PathBuf>,
        /// Host file receiving guest stdout (default: this process's stdout).
        #[arg(long)]
        stdout_file: Option<PathBuf>,
        /// Host file receiving guest stderr (default: this process's stderr).
        #[arg(long)]
        stderr_file: Option<PathBuf>,
    },
}

/// One workspace editor is selected per process. Configuration and enable
/// changes are saved in the Node installation and take effect at next start.
#[derive(Subcommand, Debug)]
pub enum ToolProfileCommand {
    /// Inspect the persisted profile and compiled package identity, without
    /// creating or changing an installation.
    Inspect,
    /// Select the editor for the next process start; preserve the root when
    /// omitted, or derive it from the real WASM /home mount on first install.
    Configure {
        #[arg(long, value_parser = ["replace", "hashline"])]
        editor: String,
        /// Existing host directory. Relative paths resolve at this command.
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Enable the package at the next process start.
    Enable,
    /// Disable the package at the next process start.
    Disable,
}

/// Environment-generation subcommands — the Nix-profile surface of the tool
/// package closure.
#[derive(Subcommand, Debug)]
pub enum ToolEnvironmentCommand {
    /// Show the selector, the recorded generations, the append-only activation
    /// log and the closure the current generation pins. Pure read.
    Status,
    /// Resolve the closure of these roots and record it as a locked
    /// generation. Nothing becomes current until it is activated.
    Prepare {
        /// `name`, `name@version`, or a `tool.<name>` unit id. Omitted means
        /// every enabled installed tool — the Nix-profile meaning of "the
        /// environment".
        #[arg(long = "root")]
        root: Vec<String>,
    },
    /// Publish a prepared generation as the current environment. The write is
    /// a compare-and-swap on the selector revision that was read.
    Activate {
        #[arg(long)]
        generation: u64,
        #[arg(long)]
        expected_revision: u64,
    },
    /// Select the previous generation of the current environment. New facts
    /// produced after the switch are never rolled back by this.
    Rollback {
        #[arg(long)]
        expected_revision: u64,
    },
}

#[derive(clap::Args, Debug, Clone, Default)]
pub struct SeatTransportArgs {
    /// Explicit tmux server socket name (`tmux -L <name>`).
    #[arg(long, conflicts_with = "tmux_socket_path")]
    pub tmux_socket: Option<String>,
    /// Explicit tmux server socket path (`tmux -S <path>`).
    #[arg(long, conflicts_with = "tmux_socket")]
    pub tmux_socket_path: Option<String>,
    /// Optional SSH host for a remote tmux server (omit for local tmux).
    #[arg(long, requires_all = ["ssh_user", "ssh_key", "ssh_known_hosts"])]
    pub ssh_host: Option<String>,
    /// Remote SSH port (used with --ssh-host).
    #[arg(long, default_value_t = 22)]
    pub ssh_port: u16,
    /// Remote SSH user (used with --ssh-host).
    #[arg(long)]
    pub ssh_user: Option<String>,
    /// Explicit private key file path (used with --ssh-host; never ambient keys).
    #[arg(long)]
    pub ssh_key: Option<PathBuf>,
    /// Explicit known_hosts file path (used with --ssh-host).
    #[arg(long)]
    pub ssh_known_hosts: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
pub enum SeatCommand {
    /// Discover running authorized tmux coding seats without mutating Store.
    Discover {
        /// Also include raw panes (including shells) in the report.
        #[arg(long)]
        all_panes: bool,
        #[command(flatten)]
        transport: SeatTransportArgs,
    },
    /// Attach an existing authorized tmux pane (`%pane_id` or
    /// `session:window.pane`) to a Shenko task with a durable SeatRecord and
    /// v2 writer lease. Always reports honest `tmux_tui` (`sdk_owned: false`).
    Attach {
        /// Existing tmux target (`%pane_id` or `session:window.pane`).
        #[arg(long)]
        target: String,
        /// Owning task UUID (defaults to this installation's subject root task).
        #[arg(long)]
        task_id: Option<shenko_types::ids::EntityId>,
        /// Pre-chosen seat record UUID (generated if omitted when not relocating).
        #[arg(long, conflicts_with = "supersedes_seat_id")]
        seat_id: Option<shenko_types::ids::EntityId>,
        /// Relocate an existing seat record to this pane instead of creating a new one.
        #[arg(long, conflicts_with = "seat_id")]
        supersedes_seat_id: Option<shenko_types::ids::EntityId>,
        /// Pre-chosen v2 writer lease UUID (generated if omitted).
        #[arg(long)]
        lease_id: Option<shenko_types::ids::EntityId>,
        /// Strictly increasing writer lease epoch (`> 0`).
        #[arg(long, default_value_t = 1)]
        lease_epoch: u64,
        /// Explicit writer fence capability string.
        #[arg(long)]
        fence_capability: Option<String>,
        #[command(flatten)]
        transport: SeatTransportArgs,
    },
    /// Inspect durable seat records and live transport status (reattaching
    /// surviving local tmux seats unless `--no-reattach` is passed).
    Fleet {
        #[arg(long)]
        task_id: Option<shenko_types::ids::EntityId>,
        /// Do not reattach surviving local tmux panes before reading fleet status.
        #[arg(long)]
        no_reattach: bool,
    },
    /// Reattach (if needed) and observe one bound seat, preserving styled ANSI
    /// `ScreenGrid` metadata, CJK widths, duplicate options and durable question
    /// revisions/fingerprints.
    Observe {
        #[arg(long)]
        seat_id: shenko_types::ids::EntityId,
        #[command(flatten)]
        transport: SeatTransportArgs,
    },
    /// Answer one open durable question on a bound seat with exact question
    /// revision/fingerprint CAS fencing, live preflight and guarded send.
    Respond {
        #[arg(long)]
        seat_id: shenko_types::ids::EntityId,
        /// Semantic question id returned by `observe`.
        #[arg(long)]
        question_id: String,
        #[arg(long)]
        option_id: Option<String>,
        #[arg(long)]
        text: Option<String>,
        #[arg(long)]
        allow: Option<bool>,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        deciding_actor: Option<String>,
        #[arg(long)]
        expected_question_revision: Option<u64>,
        #[arg(long)]
        expected_fingerprint: Option<String>,
        #[arg(long)]
        expected_seat_incarnation: Option<u64>,
        #[arg(long)]
        expected_lease_epoch: Option<u64>,
        #[arg(long)]
        operation_id: Option<shenko_types::ids::EntityId>,
        #[command(flatten)]
        transport: SeatTransportArgs,
    },
    /// Submit a prompt to a bound writable seat after live inspection under the
    /// v2 writer fence.
    Submit {
        #[arg(long)]
        seat_id: shenko_types::ids::EntityId,
        #[arg(long)]
        text: String,
        #[arg(long)]
        expected_command: Option<String>,
        /// Allow submission even when an inferred open question is visible.
        #[arg(long)]
        allow_open_questions: bool,
        #[command(flatten)]
        transport: SeatTransportArgs,
    },
    /// Retire a durable seat record and end its current writer lease.
    Retire {
        #[arg(long)]
        seat_id: shenko_types::ids::EntityId,
    },
}

#[derive(Subcommand, Debug)]
pub enum RuntimeCommand {
    /// Ask the current subject to pause after a finite step.
    Pause {
        /// Stable ID for recovery after an uncertain write; generated if omitted.
        #[arg(long)]
        request_id: Option<shenko_types::ids::EntityId>,
    },
    /// Read the durable outcome of a previously issued request.
    Status { request_id: shenko_types::ids::EntityId },
    /// Cancel an unaccepted request or resume the same controller.
    Resume { request_id: shenko_types::ids::EntityId },
}

#[derive(Subcommand, Debug)]
pub enum ChannelsCommand {
    /// Strictly read-only credential, endpoint, and gateway probe for IM
    /// channels (`qq_official`, `feishu`, `ilink`, and/or `--napcat`). Never
    /// sends messages, mutates Store/ingress spools, or prints tokens/secrets.
    Doctor {
        /// Path to channels JSON config (`qq_official`, `ilink`, `feishu`).
        #[arg(long, alias = "channels-config", env = "SHENKO_CHANNELS_CONFIG")]
        config: Option<PathBuf>,
        /// NapCat OneBot v11 WebSocket URL to probe via read-only `get_login_info`.
        #[arg(long, env = "NAPCAT_WS_URL")]
        napcat: Option<String>,
        /// Expected NapCat bot QQ number (verified against `get_login_info`).
        #[arg(long, env = "NAPCAT_BOT_QQ")]
        napcat_account: Option<u64>,
        /// Sensitive NapCat transport token (sent in Authorization header, never printed).
        #[arg(long, env = "NAPCAT_ACCESS_TOKEN")]
        napcat_access_token: Option<String>,
        /// Per-probe timeout in seconds (1..=60).
        #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u64).range(1..=60))]
        timeout_secs: u64,
        /// Also open a read-only QQ Official gateway WebSocket and wait for Hello (op 10).
        #[arg(long)]
        probe_ws: bool,
    },
}
