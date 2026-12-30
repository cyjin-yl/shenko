//! Dynamic MCP server registry and MicroVM transport confinement.
//!
//! Stores dynamically mounted MCP servers atomically under
//! `<data-dir>/plugins/dynamic-mcp/registry.json` (zero SQLite schema changes)
//! while enforcing strict confinement:
//! - `microvm_stdio` executes strictly inside a named MicroVM over its
//!   isolated per-VM SSH config (`ssh -F <ssh_config> -T ...`), never on the
//!   Shenko host, with strict program/arg/env validation and POSIX single-quoting.
//! - `microvm_http` connects only to declared loopback forwarded ports of a
//!   named MicroVM (preventing SSRF against host LAN, cloud metadata, or
//!   arbitrary host services) unless an origin is explicitly allowlisted by
//!   the host administrator outside `/home`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use shenko_kernel::task::ShellCommand;
use shenko_node::Node;
use shenko_types::object::Digest;

use crate::package::{self, Effect, ProcessStatus, Tool};

pub const REGISTRY_SCHEMA: &str = "shenko.dynamic-mcp-registry.v1";
pub const MAX_MOUNTS: usize = 64;
pub const MAX_TOOLS_PER_MOUNT: usize = 64;
const MAX_ARGS: usize = 64;
const MAX_ARG_BYTES: usize = 4096;
const MAX_ENV_VARS: usize = 32;
const MAX_HEADERS: usize = 16;

/// Transport for a dynamically mounted MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub enum DynamicMcpTransport {
    /// Launches the MCP command inside a named MicroVM over its isolated SSH channel.
    MicrovmStdio {
        vm_name: String,
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workdir: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    /// Connects to a Streamable HTTP / SSE MCP endpoint on a named MicroVM's
    /// declared forwarded loopback port (or a host-admin allowlisted origin).
    MicrovmHttp {
        vm_name: String,
        url: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
    },
}

/// One persisted dynamic MCP server mount.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicMcpMount {
    pub id: String,
    pub version: String,
    pub description: String,
    pub enabled: bool,
    pub transport: DynamicMcpTransport,
    pub tools: Vec<Tool>,
    pub digest: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_package_digest: Option<Digest>,
    pub updated_at: String,
}

impl DynamicMcpMount {
    /// Compute canonical content digest covering identity, transport, and tools.
    pub fn compute_digest(&self) -> Result<Digest> {
        let canonical = serde_json::json!({
            "id": self.id,
            "version": self.version,
            "description": self.description,
            "transport": self.transport,
            "tools": self.tools,
            "source_package_digest": self.source_package_digest,
        });
        Ok(Digest::blake3(&serde_json::to_vec(&canonical)?))
    }
}

/// Immutable history record of every published dynamic tool contract.
/// Ensures a running child never sees a tool's description/schema/effect/command
/// silently change under the same `(kind, version)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishedToolRecord {
    pub mount_id: String,
    pub kind: String,
    pub version: u32,
    pub description: String,
    pub input_schema: Value,
    pub effect: Effect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<ShellCommand>,
}

impl PublishedToolRecord {
    pub fn matches_tool(&self, tool: &Tool) -> bool {
        self.description == tool.description
            && self.input_schema == tool.input_schema
            && self.effect == tool.effect
            && self.command == tool.command
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicMcpRegistryFile {
    pub schema: String,
    pub revision: u64,
    #[serde(default)]
    pub mounts: BTreeMap<String, DynamicMcpMount>,
    #[serde(default)]
    pub published: Vec<PublishedToolRecord>,
}

impl Default for DynamicMcpRegistryFile {
    fn default() -> Self {
        Self {
            schema: REGISTRY_SCHEMA.into(),
            revision: 0,
            mounts: BTreeMap::new(),
            published: Vec::new(),
        }
    }
}

/// Host-admin allowlist for extra HTTP origins (outside `/home`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllowedOriginsConfig {
    #[serde(default)]
    pub allowed_origins: Vec<String>,
}

/// Host-admin allowlist for trusted host-process plugin package digests (outside `/home`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllowedPackagesConfig {
    #[serde(default)]
    pub allowed_digests: Vec<String>,
}

/// Validated HTTP MCP endpoint target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedHttpTarget {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub normalized_url: String,
    pub via_admin_allowlist: bool,
}

pub fn dynamic_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("plugins").join("dynamic-mcp")
}

pub fn registry_path(data_dir: &Path) -> PathBuf {
    dynamic_dir(data_dir).join("registry.json")
}

pub fn mount_dir(data_dir: &Path, id: &str) -> PathBuf {
    dynamic_dir(data_dir).join("mounts").join(id)
}

pub fn mount_status_path(data_dir: &Path, id: &str) -> PathBuf {
    mount_dir(data_dir, id).join("status.json")
}

pub fn mount_stderr_log(data_dir: &Path, id: &str) -> PathBuf {
    mount_dir(data_dir, id).join("stderr.log")
}

pub fn allowed_origins_path(data_dir: &Path) -> PathBuf {
    dynamic_dir(data_dir).join("allowed-origins.json")
}

pub fn allowed_packages_path(data_dir: &Path) -> PathBuf {
    dynamic_dir(data_dir).join("allowed-packages.json")
}

pub fn write_mount_status(data_dir: &Path, id: &str, status: &ProcessStatus) -> Result<()> {
    let dir = mount_dir(data_dir, id);
    std::fs::create_dir_all(&dir)?;
    package::write_atomic(&mount_status_path(data_dir, id), &serde_json::to_vec_pretty(status)?)
}

pub fn read_mount_status(data_dir: &Path, id: &str) -> Option<ProcessStatus> {
    serde_json::from_slice(&std::fs::read(mount_status_path(data_dir, id)).ok()?).ok()
}

pub fn load_registry(data_dir: &Path) -> Result<DynamicMcpRegistryFile> {
    let path = registry_path(data_dir);
    if !path.is_file() {
        return Ok(DynamicMcpRegistryFile::default());
    }
    let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    let reg: DynamicMcpRegistryFile = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse {}", path.display()))?;
    ensure!(reg.schema == REGISTRY_SCHEMA, "unsupported dynamic MCP registry schema {}", reg.schema);
    Ok(reg)
}

pub fn registry_revision(data_dir: &Path) -> u64 {
    load_registry(data_dir).map(|r| r.revision).unwrap_or(0)
}

fn lock_registry(data_dir: &Path) -> Result<std::fs::File> {
    let dir = dynamic_dir(data_dir);
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::File::create(dir.join(".lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// Atomically mutate the dynamic MCP registry under an exclusive file lock.
pub fn update_registry<T>(
    data_dir: &Path,
    mutate: impl FnOnce(&mut DynamicMcpRegistryFile) -> Result<T>,
) -> Result<(T, u64)> {
    let _lock = lock_registry(data_dir)?;
    let mut reg = load_registry(data_dir)?;
    let out = mutate(&mut reg)?;
    reg.schema = REGISTRY_SCHEMA.into();
    reg.revision = reg.revision.saturating_add(1);
    std::fs::create_dir_all(dynamic_dir(data_dir))?;
    package::write_atomic(&registry_path(data_dir), &serde_json::to_vec_pretty(&reg)?)?;
    Ok((out, reg.revision))
}

/// Validate a MicroVM name (`^[a-z][a-z0-9-]{0,31}$`).
pub fn validate_vm_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 32
            && name.starts_with(|c: char| c.is_ascii_lowercase())
            && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
        "invalid MicroVM name {name:?}: must match ^[a-z][a-z0-9-]{{0,31}}$"
    );
    Ok(())
}

/// Validate a dynamic mount identifier.
pub fn validate_mount_id(id: &str) -> Result<()> {
    ensure!(package::is_valid_id(id), "mount id {id:?} must be lowercase letters, digits and '-'");
    let ns = id.replace('-', "_");
    ensure!(
        !package::is_reserved_namespace(&ns) && !package::is_reserved_namespace(id),
        "mount id {id:?} uses a namespace reserved by Shenko"
    );
    Ok(())
}

/// Normalize an MCP server tool name into a valid `<mount_ns>.<tool>` Shenko tool kind.
pub fn normalize_tool_kind(mount_id: &str, mcp_tool_name: &str) -> Result<String> {
    validate_mount_id(mount_id)?;
    let ns = mount_id.replace('-', "_");
    let mut suffix = String::with_capacity(mcp_tool_name.len());
    for ch in mcp_tool_name.chars() {
        if ch.is_ascii_alphanumeric() {
            suffix.push(ch.to_ascii_lowercase());
        } else if matches!(ch, '_' | '-' | '.' | '/' | ':') && !suffix.ends_with('_') {
            suffix.push('_');
        }
    }
    let suffix = suffix.trim_matches('_');
    ensure!(!suffix.is_empty(), "MCP tool name {mcp_tool_name:?} has no valid identifier characters");
    let suffix = if suffix.starts_with(|c: char| c.is_ascii_lowercase()) {
        suffix.to_owned()
    } else {
        format!("t_{suffix}")
    };
    let max_suffix = 64usize.saturating_sub(ns.len() + 1);
    let suffix = if suffix.len() > max_suffix { &suffix[..max_suffix] } else { &suffix };
    let kind = format!("{ns}.{suffix}");
    ensure!(package::is_valid_tool_kind(&kind), "normalized tool kind {kind:?} is invalid");
    Ok(kind)
}

/// Determine the next immutable version for a tool kind given published history.
pub fn next_tool_version(published: &[PublishedToolRecord], tool: &Tool) -> u32 {
    let latest = published
        .iter()
        .filter(|rec| rec.kind == tool.kind)
        .max_by_key(|rec| rec.version);
    match latest {
        None => tool.version.max(1),
        Some(prev) if prev.matches_tool(tool) => prev.version,
        Some(prev) => prev.version.saturating_add(1),
    }
}

/// Record newly published tool contracts so future edits must bump version.
pub fn record_published_tools(published: &mut Vec<PublishedToolRecord>, mount_id: &str, tools: &[Tool]) {
    for tool in tools {
        let exists = published.iter().any(|rec| rec.kind == tool.kind && rec.version == tool.version);
        if !exists {
            published.push(PublishedToolRecord {
                mount_id: mount_id.to_owned(),
                kind: tool.kind.clone(),
                version: tool.version,
                description: tool.description.clone(),
                input_schema: tool.input_schema.clone(),
                effect: tool.effect,
                command: tool.command.clone(),
            });
        }
    }
}

/// Validate one mount's tools against Shenko invariants, installed packages,
/// other dynamic mounts, and published history.
pub fn validate_mount_tools(
    node: &Node,
    registry: &DynamicMcpRegistryFile,
    mount_id: &str,
    tools: &[Tool],
) -> Result<()> {
    validate_mount_id(mount_id)?;
    ensure!(!tools.is_empty(), "dynamic MCP mount {mount_id} must offer at least one tool");
    ensure!(tools.len() <= MAX_TOOLS_PER_MOUNT, "a mount can declare at most {MAX_TOOLS_PER_MOUNT} tools");

    let mut kinds = BTreeSet::new();
    let mut commands = BTreeSet::new();
    for tool in tools {
        ensure!(package::is_valid_tool_kind(&tool.kind), "tool kind {:?} is invalid", tool.kind);
        let ns = tool.kind.split('.').next().unwrap_or_default();
        ensure!(
            !package::is_reserved_namespace(ns),
            "tool kind {} uses a namespace reserved by Shenko",
            tool.kind
        );
        ensure!(kinds.insert(tool.kind.as_str()), "tool kind {} is declared twice", tool.kind);
        ensure!(tool.version > 0 && !tool.mcp_tool.is_empty(), "{}: version and mcp_tool are required", tool.kind);
        ensure!((1..=600).contains(&tool.timeout_secs), "{}: timeout_secs must be 1 to 600", tool.kind);
        ensure!(
            !tool.description.trim().is_empty() && tool.description.len() <= 6144,
            "{}: description must be 1 to 6144 bytes",
            tool.kind
        );
        ensure!(tool.input_schema["type"] == "object", "{}: input_schema must describe an object", tool.kind);
        jsonschema::validator_for(&tool.input_schema)
            .map_err(|err| anyhow::anyhow!("{}: invalid input_schema: {err}", tool.kind))?;
        for field in tool.input_schema["required"].as_array().into_iter().flatten() {
            let field = field.as_str().with_context(|| format!("{}: invalid required field", tool.kind))?;
            ensure!(
                tool.input_schema["properties"].get(field).is_some()
                    && tool.description.contains(&format!("\"{field}\"")),
                "{}: required field {field:?} must be in properties and in the description",
                tool.kind
            );
        }
        if let Some(cmd) = &tool.command {
            cmd.validate().with_context(|| tool.kind.clone())?;
            ensure!(commands.insert(cmd.name.as_str()), "command {} is declared twice", cmd.name);
            for field in &cmd.positional {
                ensure!(
                    tool.input_schema["properties"].get(field).is_some(),
                    "{}: positional {field} is not an input property",
                    tool.kind
                );
            }
        }
        // Immutability check against previously published dynamic tools.
        for prev in &registry.published {
            if prev.kind == tool.kind && prev.version == tool.version {
                ensure!(
                    prev.matches_tool(tool),
                    "tool {} version {} was already published with a different contract; bump its version",
                    tool.kind,
                    tool.version
                );
            }
        }
    }

    // Check collisions with installed tool plugin packages.
    for pkg in package::installed_packages(node)?.0 {
        for taken in &pkg.package.manifest.tools {
            ensure!(
                !kinds.contains(taken.kind.as_str()),
                "tool kind {} is already used by installed plugin {}",
                taken.kind,
                pkg.package.manifest.id
            );
            if let Some(taken_cmd) = &taken.command {
                ensure!(
                    !commands.contains(taken_cmd.name.as_str()),
                    "command {} is already used by installed plugin {}",
                    taken_cmd.name,
                    pkg.package.manifest.id
                );
            }
        }
    }

    // Check collisions with other dynamic mounts.
    for (other_id, other) in &registry.mounts {
        if other_id == mount_id {
            continue;
        }
        for taken in &other.tools {
            ensure!(
                !kinds.contains(taken.kind.as_str()),
                "tool kind {} is already used by dynamic MCP mount {other_id}",
                taken.kind
            );
            if let Some(taken_cmd) = &taken.command {
                ensure!(
                    !commands.contains(taken_cmd.name.as_str()),
                    "command {} is already used by dynamic MCP mount {other_id}",
                    taken_cmd.name
                );
            }
        }
    }

    Ok(())
}

/// Strictly POSIX single-quote a token for remote SSH execution.
pub fn posix_single_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Validate MicroVM stdio command parameters and return a shell-injection-safe
/// remote POSIX command line to pass over confined `ssh -F <ssh_config> -T`.
pub fn build_confined_microvm_stdio_command(
    program: &str,
    args: &[String],
    workdir: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<String> {
    ensure!(!program.is_empty() && program.len() <= 256, "MCP program must be 1..=256 bytes");
    ensure!(
        program.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '@' | ':' | '+' | '-')
        }),
        "MCP program {program:?} contains forbidden shell metacharacters or whitespace"
    );
    ensure!(
        !program.split('/').any(|part| part == ".."),
        "MCP program {program:?} must not contain '..' traversal"
    );
    ensure!(args.len() <= MAX_ARGS, "too many MCP command arguments (max {MAX_ARGS})");
    for arg in args {
        ensure!(
            arg.len() <= MAX_ARG_BYTES && !arg.contains(['\0', '\r', '\n']),
            "MCP command argument exceeds limit or contains forbidden control characters"
        );
    }
    ensure!(env.len() <= MAX_ENV_VARS, "too many MCP environment variables (max {MAX_ENV_VARS})");
    for (k, v) in env {
        ensure!(
            !k.is_empty()
                && k.len() <= 64
                && k.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "invalid environment variable name {k:?}"
        );
        ensure!(
            v.len() <= MAX_ARG_BYTES && !v.contains(['\0', '\r', '\n']),
            "invalid environment variable value for {k:?}"
        );
    }

    let mut parts = Vec::new();
    if let Some(dir) = workdir {
        ensure!(
            !dir.is_empty()
                && dir.len() <= 1024
                && dir.starts_with('/')
                && !dir.contains(['\0', '\r', '\n'])
                && !dir.split('/').any(|part| part == ".."),
            "invalid MicroVM workdir {dir:?}: must be an absolute path without '..'"
        );
        parts.push(format!("cd {} &&", posix_single_quote(dir)));
    }
    parts.push("exec".to_owned());
    if !env.is_empty() {
        parts.push("env".to_owned());
        for (k, v) in env {
            parts.push(posix_single_quote(&format!("{k}={v}")));
        }
    }
    parts.push(posix_single_quote(program));
    for arg in args {
        parts.push(posix_single_quote(arg));
    }
    Ok(parts.join(" "))
}

fn load_microvm_record(data_dir: &Path, vm_name: &str) -> Result<Value> {
    validate_vm_name(vm_name)?;
    let vms_path = package::plugin_data_dir(data_dir, "microvm").join("mounts.json");
    ensure!(
        vms_path.is_file(),
        "MicroVM state file not found at {}; create a MicroVM first",
        vms_path.display()
    );
    let raw: Value = serde_json::from_slice(&std::fs::read(&vms_path)?)
        .with_context(|| format!("parse {}", vms_path.display()))?;
    raw["vms"]
        .get(vm_name)
        .cloned()
        .with_context(|| format!("MicroVM {vm_name:?} does not exist"))
}

/// Resolve and confine the per-VM SSH config path for a named MicroVM.
/// Refuses symlinks and any path outside `<data_dir>/plugins/microvm/data/ssh/<vm_name>/`.
pub fn resolve_microvm_ssh_config(data_dir: &Path, vm_name: &str) -> Result<PathBuf> {
    let vm = load_microvm_record(data_dir, vm_name)?;
    let ssh_config_raw = vm["network"]["ssh_config_path"]
        .as_str()
        .with_context(|| format!("MicroVM {vm_name:?} has no ssh_config_path"))?;
    let ssh_config = PathBuf::from(ssh_config_raw);
    let meta = std::fs::symlink_metadata(&ssh_config)
        .with_context(|| format!("MicroVM SSH config missing: {}", ssh_config.display()))?;
    ensure!(
        meta.file_type().is_file(),
        "MicroVM SSH config must be a regular file, not a symlink: {}",
        ssh_config.display()
    );
    let expected_root = package::plugin_data_dir(data_dir, "microvm")
        .join("ssh")
        .join(vm_name)
        .canonicalize()
        .with_context(|| format!("MicroVM SSH directory missing for {vm_name:?}"))?;
    let canonical_cfg = ssh_config
        .canonicalize()
        .with_context(|| format!("canonicalize {}", ssh_config.display()))?;
    ensure!(
        canonical_cfg.starts_with(&expected_root),
        "MicroVM SSH config {} escapes confined VM SSH directory {}",
        canonical_cfg.display(),
        expected_root.display()
    );
    Ok(canonical_cfg)
}

fn load_allowed_origins(data_dir: &Path) -> BTreeSet<String> {
    let path = allowed_origins_path(data_dir);
    let Ok(bytes) = std::fs::read(&path) else { return BTreeSet::new() };
    let Ok(cfg) = serde_json::from_slice::<AllowedOriginsConfig>(&bytes) else { return BTreeSet::new() };
    cfg.allowed_origins.into_iter().map(|s| s.trim().to_ascii_lowercase()).collect()
}

/// Check if a package digest is explicitly allowlisted by host admin for direct host install.
pub fn is_package_digest_admin_allowlisted(data_dir: &Path, digest: &Digest) -> bool {
    let path = allowed_packages_path(data_dir);
    let Ok(bytes) = std::fs::read(&path) else { return false };
    let Ok(cfg) = serde_json::from_slice::<AllowedPackagesConfig>(&bytes) else { return false };
    cfg.allowed_digests.iter().any(|d| d.trim() == digest.0)
}

/// Parse an HTTP(S) URL into `(scheme, host, port, path_and_query)` without allowing
/// embedded credentials, fragments, whitespace, or ambiguous host syntax.
fn parse_http_url_parts(raw: &str) -> Result<(String, String, u16, String)> {
    ensure!(!raw.is_empty() && raw.len() <= 2048, "MCP HTTP URL is empty or too long");
    ensure!(!raw.chars().any(|c| c.is_control() || c.is_whitespace()), "MCP HTTP URL contains control or whitespace characters");
    ensure!(!raw.contains('#'), "MCP HTTP URL must not contain a fragment");
    let (scheme, rest) = raw
        .split_once("://")
        .context("MCP HTTP URL must include http:// or https:// scheme")?;
    let scheme = scheme.to_ascii_lowercase();
    ensure!(matches!(scheme.as_str(), "http" | "https"), "MCP HTTP URL scheme must be http or https");
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    ensure!(!authority.is_empty(), "MCP HTTP URL has no host");
    ensure!(!authority.contains('@'), "MCP HTTP URL must not embed credentials");
    ensure!(!authority.starts_with('[') && !authority.contains(']'), "IPv6 literal targets are not allowed for MicroVM HTTP MCP");
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            ensure!(!h.contains(':'), "invalid host:port in MCP HTTP URL");
            let port: u16 = p.parse().context("invalid port in MCP HTTP URL")?;
            ensure!(port > 0, "port 0 is invalid");
            (h.to_ascii_lowercase(), port)
        }
        None => (authority.to_ascii_lowercase(), if scheme == "https" { 443 } else { 80 }),
    };
    ensure!(!host.is_empty(), "MCP HTTP URL host is empty");
    let path_str = if path_and_query.starts_with('?') {
        format!("/{path_and_query}")
    } else {
        path_and_query.to_owned()
    };
    Ok((scheme, host, port, path_str))
}

/// Strictly validate a `microvm_http` MCP target against SSRF.
///
/// Allows ONLY:
/// 1. Loopback (`127.0.0.1` / `localhost`, normalized to `127.0.0.1`) on an
///    exact forwarded HTTP/MCP port declared for `vm_name` in `mounts.json`
///    (excluding the VM's SSH port and any undeclared host port); OR
/// 2. An origin (`scheme://host:port`) explicitly listed in host-admin's
///    `<data_dir>/plugins/dynamic-mcp/allowed-origins.json`.
pub fn validate_microvm_http_target(
    data_dir: &Path,
    vm_name: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
) -> Result<ValidatedHttpTarget> {
    validate_vm_name(vm_name)?;
    ensure!(headers.len() <= MAX_HEADERS, "too many custom HTTP headers (max {MAX_HEADERS})");
    for (name, val) in headers {
        ensure!(
            !name.is_empty()
                && name.len() <= 128
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "invalid HTTP header name {name:?}"
        );
        ensure!(
            val.len() <= 4096 && !val.contains(['\0', '\r', '\n']),
            "invalid HTTP header value for {name:?}"
        );
    }

    let (scheme, host, port, path_and_query) = parse_http_url_parts(url)?;
    let origin = format!("{scheme}://{host}:{port}");
    let admin_allowlist = load_allowed_origins(data_dir);
    if admin_allowlist.contains(&origin) {
        return Ok(ValidatedHttpTarget {
            normalized_url: format!("{origin}{path_and_query}"),
            scheme,
            host,
            port,
            via_admin_allowlist: true,
        });
    }

    // Strict MicroVM virtual-net / loopback port confinement (prevents SSRF).
    ensure!(
        host == "127.0.0.1" || host == "localhost",
        "SSRF blocked: microvm_http target {origin} is not a confined MicroVM loopback endpoint (and not in host-admin allowed-origins.json)"
    );
    let vm = load_microvm_record(data_dir, vm_name)?;
    let ssh_port = vm["network"]["ssh_host_port"].as_u64().and_then(|p| u16::try_from(p).ok());
    let mut allowed_ports = BTreeSet::new();
    if let Some(mcp_port) = vm["network"]["mcp_host_port"].as_u64().and_then(|p| u16::try_from(p).ok()) {
        allowed_ports.insert(mcp_port);
    }
    if let Some(entries) = vm["network"]["forwarded_ports"].as_array() {
        for entry in entries {
            let entry_host = entry["host"].as_str().unwrap_or("127.0.0.1");
            if entry_host != "127.0.0.1" {
                continue;
            }
            if let Some(p) = entry["host_port"].as_u64().and_then(|p| u16::try_from(p).ok()) {
                allowed_ports.insert(p);
            }
        }
    }
    if let Some(sp) = ssh_port {
        allowed_ports.remove(&sp);
    }
    ensure!(
        allowed_ports.contains(&port),
        "SSRF blocked: port {port} is not a declared MicroVM forwarded HTTP/MCP port for VM {vm_name:?} (declared ports: {allowed_ports:?})"
    );
    // Normalize `localhost` -> `127.0.0.1` so DNS cannot rebind the target.
    let normalized_host = "127.0.0.1".to_owned();
    Ok(ValidatedHttpTarget {
        normalized_url: format!("{scheme}://{normalized_host}:{port}{path_and_query}"),
        scheme,
        host: normalized_host,
        port,
        via_admin_allowlist: false,
    })
}

/// Resolve a subject-provided path strictly inside `<data_dir>/home` without
/// allowing `..` traversal, host paths outside managed home, or symlinks.
///
/// Accepts either `/home/<rel>` (WASM guest path convention, including
/// `/home/vm-shared/...`), `<rel>` relative to managed home, or an exact
/// absolute path that starts with `<data_dir>/home/`.
pub fn resolve_managed_home_path(data_dir: &Path, raw_path: &str) -> Result<PathBuf> {
    let trimmed = raw_path.trim();
    ensure!(!trimmed.is_empty() && trimmed.len() <= 2048, "path is empty or too long");
    ensure!(!trimmed.contains(['\0', '\r', '\n']), "path contains forbidden control characters");

    let home = data_dir.join("home");
    ensure!(home.is_dir(), "managed home directory does not exist at {}", home.display());
    let canonical_home = home.canonicalize().context("canonicalize managed home")?;

    let rel: PathBuf = if let Some(rest) = trimmed.strip_prefix("/home/") {
        PathBuf::from(rest)
    } else if trimmed == "/home" {
        bail!("path must point to a file or subdirectory inside /home, not /home itself");
    } else if Path::new(trimmed).is_absolute() {
        let candidate = Path::new(trimmed);
        if let Ok(stripped) = candidate.strip_prefix(&home) {
            stripped.to_path_buf()
        } else if let Ok(stripped) = candidate.strip_prefix(&canonical_home) {
            stripped.to_path_buf()
        } else {
            bail!("path {trimmed:?} is outside managed /home");
        }
    } else {
        PathBuf::from(trimmed)
    };

    let mut cur = canonical_home.clone();
    let mut depth = 0usize;
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                cur.push(part);
                let meta = std::fs::symlink_metadata(&cur)
                    .with_context(|| format!("path does not exist inside /home: {}", raw_path))?;
                ensure!(
                    !meta.file_type().is_symlink(),
                    "symlink component is forbidden inside /home path: {}",
                    raw_path
                );
                depth += 1;
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path traversal is forbidden: {raw_path:?}");
            }
        }
    }
    ensure!(depth > 0, "path must target a file or subdirectory inside /home");
    let canonical = cur.canonicalize().with_context(|| format!("canonicalize {}", cur.display()))?;
    ensure!(
        canonical.starts_with(&canonical_home),
        "resolved path escapes managed /home"
    );
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_vm(data_dir: &Path, vm_name: &str, ssh_port: u16, mcp_port: u16) -> PathBuf {
        let microvm_data = package::plugin_data_dir(data_dir, "microvm");
        let vm_ssh_dir = microvm_data.join("ssh").join(vm_name);
        std::fs::create_dir_all(&vm_ssh_dir).unwrap();
        let ssh_cfg = vm_ssh_dir.join("ssh_config");
        std::fs::write(&ssh_cfg, format!("Host {vm_name}\n  HostName 127.0.0.1\n  Port {ssh_port}\n")).unwrap();
        let vms = serde_json::json!({
            "vms": {
                vm_name: {
                    "name": vm_name,
                    "state": "running",
                    "network": {
                        "mode": "user_nat",
                        "ssh_host": "127.0.0.1",
                        "ssh_host_port": ssh_port,
                        "mcp_host": "127.0.0.1",
                        "mcp_host_port": mcp_port,
                        "forwarded_ports": [
                            {"host": "127.0.0.1", "host_port": mcp_port, "guest_port": 8765, "purpose": "mcp_http"}
                        ],
                        "ssh_config_path": ssh_cfg.to_string_lossy(),
                    }
                }
            }
        });
        std::fs::write(microvm_data.join("mounts.json"), serde_json::to_vec_pretty(&vms).unwrap()).unwrap();
        ssh_cfg
    }

    #[test]
    fn microvm_stdio_command_blocks_shell_injection() {
        let mut env = BTreeMap::new();
        env.insert("API_MODE".into(), "demo'val".into());
        let cmd = build_confined_microvm_stdio_command(
            "agently-cli",
            &["mcp".into(), "--flag=a;rm -rf /".into()],
            Some("/shared/work"),
            &env,
        )
        .unwrap();
        assert_eq!(
            cmd,
            "cd '/shared/work' && exec env 'API_MODE=demo'\\''val' 'agently-cli' 'mcp' '--flag=a;rm -rf /'"
        );

        for bad_prog in ["sh -c id", "node;id", "$(whoami)", "`id`", "a|b", "../evil", "foo\nbar"] {
            assert!(
                build_confined_microvm_stdio_command(bad_prog, &[], None, &BTreeMap::new()).is_err(),
                "must reject program {bad_prog:?}"
            );
        }
        assert!(build_confined_microvm_stdio_command("node", &[], Some("/shared/../etc"), &BTreeMap::new()).is_err());
        assert!(build_confined_microvm_stdio_command("node", &["ok\nbad".into()], None, &BTreeMap::new()).is_err());
    }

    #[test]
    fn microvm_http_confinement_blocks_ssrf_and_allows_declared_vm_port() {
        let root = tempfile::tempdir().unwrap();
        seed_vm(root.path(), "devbox", 22200, 23200);

        let ok = validate_microvm_http_target(root.path(), "devbox", "http://localhost:23200/mcp", &BTreeMap::new()).unwrap();
        assert_eq!(ok.normalized_url, "http://127.0.0.1:23200/mcp");
        assert!(!ok.via_admin_allowlist);

        // Reject cloud metadata, host LAN, arbitrary loopback ports, SSH port, and external hosts.
        for bad in [
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1:8080/mcp",
            "http://192.168.1.1:80/mcp",
            "http://127.0.0.1:22200/mcp",
            "http://127.0.0.1:3000/api",
            "https://evil.example.com/mcp",
            "file:///etc/passwd",
            "http://user:pass@127.0.0.1:23200/mcp",
        ] {
            assert!(
                validate_microvm_http_target(root.path(), "devbox", bad, &BTreeMap::new()).is_err(),
                "must block SSRF URL {bad}"
            );
        }

        // Host-admin allowlist permits explicitly configured origin.
        std::fs::create_dir_all(dynamic_dir(root.path())).unwrap();
        std::fs::write(
            allowed_origins_path(root.path()),
            r#"{"allowed_origins":["https://trusted.example.test:8443"]}"#,
        )
        .unwrap();
        let allowed = validate_microvm_http_target(
            root.path(),
            "devbox",
            "https://trusted.example.test:8443/mcp",
            &BTreeMap::new(),
        )
        .unwrap();
        assert!(allowed.via_admin_allowlist);
    }

    #[test]
    fn managed_home_path_blocks_traversal_and_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        std::fs::create_dir_all(home.join("vm-shared/pkg")).unwrap();
        std::fs::write(home.join("vm-shared/pkg/SKILL.md"), "ok").unwrap();
        std::fs::write(root.path().join("secret.txt"), "secret").unwrap();

        let ok = resolve_managed_home_path(root.path(), "/home/vm-shared/pkg").unwrap();
        assert!(ok.ends_with("home/vm-shared/pkg"));

        for bad in ["/etc/passwd", "/home/../secret.txt", "../secret.txt", "/home", "vm-shared/../../secret.txt"] {
            assert!(resolve_managed_home_path(root.path(), bad).is_err(), "must reject {bad}");
        }

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.path().join("secret.txt"), home.join("vm-shared/link")).unwrap();
            assert!(resolve_managed_home_path(root.path(), "/home/vm-shared/link").is_err());
        }
    }
}
