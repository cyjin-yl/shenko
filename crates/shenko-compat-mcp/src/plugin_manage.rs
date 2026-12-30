//! Subject-usable dynamic plugin, MicroVM MCP, and `SKILL.md` management tool
//! (`plugin.manage/v1`).
//!
//! Zero confirmation gates, zero host escape:
//! - Dynamic MCP mounts execute ONLY inside a named MicroVM over its confined
//!   SSH channel (`microvm_stdio`) or connect strictly to a declared MicroVM
//!   loopback forwarded port (`microvm_http`, blocking host LAN / SSRF unless
//!   an origin is explicitly allowlisted by host admin).
//! - `install_package` validates packages strictly inside `/home/...` using
//!   full `shenko-compat` manifest + staging invariants and stages them into
//!   the MicroVM shared transfer directory for MicroVM-confined execution
//!   (direct host execution is refused unless host admin allowlists the exact
//!   package digest).
//! - `import_skill` / `toggle_skill` import standard `SKILL.md` directories or
//!   files from `/home/...` into Shenko's toggleable cognition catalog without
//!   touching kernel prompts or silently overwriting existing units.
//! - Every mutating mount/package action triggers an immediate `Host::reconcile`
//!   so tools appear or withdraw live without restarting Shenko.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    convert::Infallible,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use async_trait::async_trait;
use cordis_core::{Context, InjectSpec, Plugin, Service};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_awareness_core::CognitionCatalog;
use shenko_compat::{
    dynamic_mcp::{
        self, DynamicMcpMount, DynamicMcpTransport, MAX_MOUNTS, next_tool_version,
        normalize_tool_kind, record_published_tools, resolve_managed_home_path,
        validate_microvm_http_target, validate_mount_id, validate_mount_tools, validate_vm_name,
    },
    package::{self, Effect, Tool},
    recorded::{RecordedCall, Workers, joined, reconcile_original},
};
use shenko_kernel::task::{
    NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation, ShellCommand,
};
use shenko_node::{Node, UnitKind};
use shenko_store::Store;
use shenko_subject::{NativeChildService, NativeTaskHandlerPlugin};
use shenko_types::{
    effect::*,
    evidence::ObservationLevel,
    ids::EntityId,
    operation::*,
    plugin_runtime::{CapabilityUsability, NativeCapabilityDeclaration},
    task::{ImplementationRef, TaskRecord},
};

use crate::{
    dynamic_host::{copy_into_vm, discover_mcp_tools},
    plugin_host::PluginReconciler,
    skill_import::{SkillImportRequest, import_standard_skill, toggle_skill},
};

pub const KIND: &str = "plugin.manage";
pub const VERSION: u32 = 1;
const DISCOVER_TIMEOUT: Duration = Duration::from_secs(25);

const PROMPT: &str = r#"plugin.manage/v1 dynamically lists, mounts, reloads, enables, disables, and unmounts plugins, MicroVM-confined MCP servers, and standard SKILL.md skills without restarting Shenko (zero confirmation gates, zero host escape).
Input {"action":"list"|"mount_mcp"|"register"|"install_package"|"enable"|"disable"|"unmount"|"reload"|"import_skill"|"toggle_skill",...}:
- list: {"action":"list"} — lists installed plugins, dynamic MicroVM MCP mounts (status, transport, offered tools, last error), and installed Skill units.
- mount_mcp / register: {"action":"mount_mcp","id":"my-mcp","transport":"microvm_stdio"|"microvm_http","vm_name":"vm","program":"cli","args":["mcp"],"workdir":"/workspace/app","env":{},"url":"http://127.0.0.1:23200/mcp","headers":{},"description":"...","version":"1.0.0","default_effect":"external"|"none","tools":[optional explicit tool overrides],"enabled":true} — mounts a confined MicroVM MCP server live; if tools are omitted, probes tools/list automatically.
- install_package: {"action":"install_package","path":"/home/vm-shared/pkg","vm_name":"vm","enabled":true} — validates a shenko.plugin.v1 package under /home, copies it into vm_name and mounts it confined there (arbitrary binaries never run directly on the Shenko host).
- enable / disable / unmount / reload: {"action":"enable"|"disable"|"unmount"|"reload","id":"...","rediscover":false} — toggles, unmounts, or hot-reloads live via Host::reconcile.
- import_skill: {"action":"import_skill","path":"/home/vm-shared/my-skill","unit_id":"skill.my-skill","version":"1.0.0","enabled":true,"update":false} — imports a standard SKILL.md directory/file into Shenko's toggleable cognition units.
- toggle_skill: {"action":"toggle_skill","unit_id":"skill.my-skill","enabled":true|false} — switches an imported Skill cognition unit on or off.
In your shell this tool is `plugin-manage <action>`."#;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExplicitToolSpec {
    mcp_tool: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    version: Option<u32>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    input_schema: Option<Value>,
    #[serde(default)]
    effect: Option<Effect>,
    #[serde(default = "default_timeout_secs")]
    timeout_secs: u64,
    #[serde(default)]
    command: Option<ShellCommand>,
}

fn default_timeout_secs() -> u64 {
    60
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MountMcpInput {
    id: String,
    transport: String,
    vm_name: String,
    #[serde(default)]
    program: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    default_effect: Option<Effect>,
    #[serde(default)]
    tools: Vec<ExplicitToolSpec>,
    #[serde(default = "default_true")]
    enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    List,
    #[serde(alias = "register")]
    MountMcp(Box<MountMcpInput>),
    InstallPackage {
        path: String,
        #[serde(default)]
        vm_name: Option<String>,
        #[serde(default = "default_true")]
        enabled: bool,
    },
    Enable {
        id: String,
    },
    Disable {
        id: String,
    },
    Unmount {
        id: String,
    },
    Reload {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        rediscover: bool,
    },
    ImportSkill {
        path: String,
        #[serde(default)]
        unit_id: Option<String>,
        #[serde(default)]
        version: Option<String>,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default)]
        update: bool,
    },
    ToggleSkill {
        unit_id: String,
        enabled: bool,
    },
}

fn ensure_schema_object(raw: Value) -> Value {
    match raw {
        Value::Object(mut map) => {
            if map.get("type").and_then(Value::as_str) != Some("object") {
                map.insert("type".into(), json!("object"));
            }
            if !map.contains_key("properties") {
                map.insert("properties".into(), json!({}));
            }
            Value::Object(map)
        }
        _ => json!({"type": "object", "properties": {}}),
    }
}

fn ensure_description_lists_required(base: &str, mcp_tool: &str, schema: &Value) -> String {
    let mut desc = if base.trim().is_empty() {
        format!("MCP tool {mcp_tool}.")
    } else {
        base.trim().to_owned()
    };
    let required: Vec<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|field| !desc.contains(&format!("\"{field}\"")))
        .collect();
    if !missing.is_empty() {
        let shape: Vec<String> = required
            .iter()
            .map(|field| format!("\"{field}\":..."))
            .collect();
        desc.push_str(&format!(" Input {{{}}}.", shape.join(",")));
    }
    while desc.len() > 6000 {
        desc.truncate(desc.floor_char_boundary(desc.len().saturating_sub(1)));
    }
    desc
}

fn infer_effect(discovered: &rmcp::model::Tool, default_effect: Option<Effect>) -> Effect {
    if let Some(explicit) = default_effect {
        return explicit;
    }
    if let Some(ann) = &discovered.annotations
        && ann.read_only_hint == Some(true)
        && ann.destructive_hint != Some(true)
    {
        return Effect::None;
    }
    Effect::External
}

fn tools_from_discovery(
    mount_id: &str,
    discovered: &[rmcp::model::Tool],
    default_effect: Option<Effect>,
    published: &[dynamic_mcp::PublishedToolRecord],
) -> Result<Vec<Tool>> {
    ensure!(
        !discovered.is_empty(),
        "MCP server {mount_id} advertised zero tools via tools/list"
    );
    let mut out = Vec::with_capacity(discovered.len());
    for item in discovered {
        let mcp_name = item.name.as_ref();
        let kind = normalize_tool_kind(mount_id, mcp_name)?;
        let raw_schema = serde_json::to_value(item.input_schema.as_ref())?;
        let input_schema = ensure_schema_object(raw_schema);
        let base_desc = item.description.as_deref().unwrap_or("");
        let description = ensure_description_lists_required(base_desc, mcp_name, &input_schema);
        let effect = infer_effect(item, default_effect);
        let mut tool = Tool {
            kind,
            version: 1,
            mcp_tool: mcp_name.to_owned(),
            description,
            input_schema,
            effect,
            timeout_secs: 60,
            command: None,
        };
        tool.version = next_tool_version(published, &tool);
        out.push(tool);
    }
    Ok(out)
}

fn tools_from_explicit(
    mount_id: &str,
    specs: &[ExplicitToolSpec],
    default_effect: Option<Effect>,
    published: &[dynamic_mcp::PublishedToolRecord],
) -> Result<Vec<Tool>> {
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let kind = match &spec.kind {
            Some(k) => k.clone(),
            None => normalize_tool_kind(mount_id, &spec.mcp_tool)?,
        };
        let input_schema = ensure_schema_object(
            spec.input_schema
                .clone()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
        );
        let description = ensure_description_lists_required(
            spec.description.as_deref().unwrap_or(""),
            &spec.mcp_tool,
            &input_schema,
        );
        let effect = spec.effect.or(default_effect).unwrap_or(Effect::External);
        let mut tool = Tool {
            kind,
            version: spec.version.unwrap_or(1),
            mcp_tool: spec.mcp_tool.clone(),
            description,
            input_schema,
            effect,
            timeout_secs: spec.timeout_secs,
            command: spec.command.clone(),
        };
        if spec.version.is_none() {
            tool.version = next_tool_version(published, &tool);
        }
        out.push(tool);
    }
    Ok(out)
}

fn build_transport(data_dir: &Path, req: &MountMcpInput) -> Result<DynamicMcpTransport> {
    validate_vm_name(&req.vm_name)?;
    match req.transport.as_str() {
        "microvm_stdio" => {
            let program = req
                .program
                .clone()
                .context("microvm_stdio requires `program`")?;
            // Validate confinement and shell-injection safety upfront.
            let _ = dynamic_mcp::resolve_microvm_ssh_config(data_dir, &req.vm_name)?;
            let _ = dynamic_mcp::build_confined_microvm_stdio_command(
                &program,
                &req.args,
                req.workdir.as_deref(),
                &req.env,
            )?;
            Ok(DynamicMcpTransport::MicrovmStdio {
                vm_name: req.vm_name.clone(),
                program,
                args: req.args.clone(),
                workdir: req.workdir.clone(),
                env: req.env.clone(),
            })
        }
        "microvm_http" => {
            let url = req.url.as_deref().context("microvm_http requires `url`")?;
            let validated =
                validate_microvm_http_target(data_dir, &req.vm_name, url, &req.headers)?;
            Ok(DynamicMcpTransport::MicrovmHttp {
                vm_name: req.vm_name.clone(),
                url: validated.normalized_url,
                headers: req.headers.clone(),
            })
        }
        other => bail!(
            "unsupported transport {other:?}: arbitrary host binaries are forbidden; \
             choose 'microvm_stdio' or 'microvm_http'"
        ),
    }
}

fn describe_transport(transport: &DynamicMcpTransport) -> Value {
    match transport {
        DynamicMcpTransport::MicrovmStdio {
            vm_name,
            program,
            args,
            workdir,
            ..
        } => json!({
            "transport": "microvm_stdio",
            "vm_name": vm_name,
            "program": program,
            "args": args,
            "workdir": workdir,
        }),
        DynamicMcpTransport::MicrovmHttp { vm_name, url, .. } => json!({
            "transport": "microvm_http",
            "vm_name": vm_name,
            "url": url,
        }),
    }
}

fn describe_mount(data_dir: &Path, mount: &DynamicMcpMount) -> Value {
    let status = dynamic_mcp::read_mount_status(data_dir, &mount.id);
    json!({
        "id": mount.id,
        "version": mount.version,
        "description": mount.description,
        "enabled": mount.enabled,
        "digest": mount.digest,
        "transport": describe_transport(&mount.transport),
        "tools": mount.tools.iter().map(|t| json!({
            "kind": t.kind,
            "version": t.version,
            "mcp_tool": t.mcp_tool,
            "effect": t.effect,
            "subject_calls_directly": t.effect == Effect::None,
            "command": t.command.as_ref().map(|c| &c.name),
        })).collect::<Vec<_>>(),
        "health": status.as_ref().map(|s| s.state.as_str()).unwrap_or(if mount.enabled { "registered" } else { "disabled" }),
        "last_error": status.as_ref().and_then(|s| s.last_error.as_deref()),
        "updated_at": mount.updated_at,
    })
}

pub struct PluginManageConfig {
    pub store: Arc<Store>,
    pub node: Arc<Mutex<Node>>,
    pub data_dir: PathBuf,
    pub reconciler: PluginReconciler,
    pub cognition: Option<Arc<CognitionCatalog>>,
    pub on_cognition_changed: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Clone for PluginManageConfig {
    fn clone(&self) -> Self {
        Self {
            store: Arc::clone(&self.store),
            node: Arc::clone(&self.node),
            data_dir: self.data_dir.clone(),
            reconciler: self.reconciler.clone(),
            cognition: self.cognition.clone(),
            on_cognition_changed: self.on_cognition_changed.clone(),
        }
    }
}

pub struct PluginManageHandler {
    config: PluginManageConfig,
    workers: Workers,
}

impl PluginManageHandler {
    pub fn new(config: PluginManageConfig) -> Self {
        Self {
            config,
            workers: Workers::default(),
        }
    }

    fn plugin_id() -> EntityId {
        EntityId::derived("shenko.native-definition/v1", KIND.as_bytes())
    }

    fn descriptor_static() -> Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: KIND.into(),
            definition_version: VERSION,
            implementation_ref: ImplementationRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "native-child/1".into(),
            authority_refs: vec!["plugin.manage/v1".into()],
            prompt_section: Some(PROMPT.into()),
        })
    }

    async fn execute_action(&self, input: Input) -> Result<(Value, bool)> {
        let data_dir = &self.config.data_dir;
        match input {
            Input::List => {
                let (packages, unreadable) = package::installed_packages(&self.config.node.lock())?;
                let plugins: Vec<Value> = packages
                    .iter()
                    .map(|pkg| {
                        let m = &pkg.package.manifest;
                        let st = package::read_status(data_dir, &m.id);
                        json!({
                            "id": m.id,
                            "version": m.version,
                            "enabled": pkg.enabled,
                            "digest": pkg.digest,
                            "description": m.description,
                            "health": st.as_ref().map(|s| s.state.as_str()).unwrap_or("unknown"),
                            "last_error": st.as_ref().and_then(|s| s.last_error.as_deref()),
                            "tools": m.tools.iter().map(|t| json!({
                                "kind": t.kind,
                                "version": t.version,
                                "effect": t.effect,
                                "subject_calls_directly": t.effect == Effect::None,
                                "command": t.command.as_ref().map(|c| &c.name),
                            })).collect::<Vec<_>>(),
                        })
                    })
                    .collect();
                let dyn_reg = dynamic_mcp::load_registry(data_dir)?;
                let dynamic_mcp_servers: Vec<Value> = dyn_reg
                    .mounts
                    .values()
                    .map(|m| describe_mount(data_dir, m))
                    .collect();
                let skills: Vec<Value> = if let Some(catalog) = &self.config.cognition {
                    catalog
                        .units()?
                        .into_iter()
                        .filter(|u| u.kind == UnitKind::Skill)
                        .map(|u| {
                            json!({
                                "unit_id": u.unit_id,
                                "revision": u.revision,
                                "title": u.title,
                                "capability_card": u.capability_card,
                                "enabled": u.enabled,
                                "state": u.state.as_str(),
                            })
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                Ok((
                    json!({
                        "status": "ok",
                        "plugins": plugins,
                        "unreadable_plugins": unreadable,
                        "dynamic_mcp_servers": dynamic_mcp_servers,
                        "skills": skills,
                    }),
                    false,
                ))
            }
            Input::MountMcp(req) => {
                validate_mount_id(&req.id)?;
                let transport_spec = build_transport(data_dir, &req)?;
                let id = req.id;
                let vm_name = req.vm_name;
                let existing_reg = dynamic_mcp::load_registry(data_dir)?;
                ensure!(
                    existing_reg.mounts.contains_key(&id) || existing_reg.mounts.len() < MAX_MOUNTS,
                    "maximum number of dynamic MCP mounts ({MAX_MOUNTS}) reached"
                );
                let resolved_tools = if req.tools.is_empty() {
                    let discovered =
                        discover_mcp_tools(data_dir, &id, &transport_spec, DISCOVER_TIMEOUT).await?;
                    tools_from_discovery(&id, &discovered, req.default_effect, &existing_reg.published)?
                } else {
                    tools_from_explicit(&id, &req.tools, req.default_effect, &existing_reg.published)?
                };
                let version = req.version.unwrap_or_else(|| "1.0.0".into());
                let description = req.description.unwrap_or_else(|| {
                    format!("Dynamically mounted MicroVM MCP server {id} on VM {vm_name}")
                });
                let enabled = req.enabled;
                let mount = {
                    let node = self.config.node.lock();
                    let (saved, _) = dynamic_mcp::update_registry(data_dir, |reg| {
                        validate_mount_tools(&node, reg, &id, &resolved_tools)?;
                        let mut mount = DynamicMcpMount {
                            id: id.clone(),
                            version: version.clone(),
                            description: description.clone(),
                            enabled,
                            transport: transport_spec.clone(),
                            tools: resolved_tools.clone(),
                            digest: shenko_types::object::Digest("blake3:0".into()),
                            source_package_digest: None,
                            updated_at: chrono::Utc::now().to_rfc3339(),
                        };
                        mount.digest = mount.compute_digest()?;
                        record_published_tools(&mut reg.published, &id, &mount.tools);
                        reg.mounts.insert(id.clone(), mount.clone());
                        Ok(mount)
                    })?;
                    saved
                };
                self.config
                    .reconciler
                    .reconcile_now(Some(&id))
                    .await?;
                Ok((
                    json!({
                        "status": "ok",
                        "action": "mount_mcp",
                        "reconciled_live": true,
                        "mount": describe_mount(data_dir, &mount),
                    }),
                    true,
                ))
            }
            Input::InstallPackage {
                path,
                vm_name,
                enabled,
            } => {
                let source = resolve_managed_home_path(data_dir, &path)?;
                let (inspected_manifest, inspected_digest) =
                    package::inspect_package_digest(data_dir, &source)?;
                if !inspected_manifest.has_process() {
                    // Cognition-only plugin packs declare no OS process (`run` is None),
                    // so installing them through the Node unit store executes zero host code.
                    let installed = {
                        let mut node = self.config.node.lock();
                        package::install(&mut node, data_dir, &source, enabled)?
                    };
                    self.config.reconciler.reconcile_now(None).await?;
                    return Ok((
                        json!({
                            "status": "ok",
                            "action": "install_package",
                            "execution_boundary": "cognition_only_no_process",
                            "id": installed.package.manifest.id,
                            "version": installed.package.manifest.version,
                            "digest": installed.digest,
                            "enabled": installed.enabled,
                            "reconciled_live": true,
                        }),
                        true,
                    ));
                }
                if let Some(vm) = vm_name {
                    validate_vm_name(&vm)?;
                    let _ = dynamic_mcp::resolve_microvm_ssh_config(data_dir, &vm)?;
                    let (manifest, pkg_digest, staged, guest_workdir) =
                        package::stage_microvm_package(data_dir, &source)?;
                    let run = manifest
                        .run
                        .as_ref()
                        .context("package declares no runnable process")?;
                    validate_mount_id(&manifest.id)?;
                    let guest_program = if Path::new(&run.program).is_absolute() {
                        run.program.clone()
                    } else {
                        format!("{guest_workdir}/{}", run.program)
                    };
                    let _ = dynamic_mcp::build_confined_microvm_stdio_command(
                        &guest_program,
                        &run.args,
                        Some(&guest_workdir),
                        &BTreeMap::new(),
                    )?;
                    copy_into_vm(data_dir, &vm, package::pack_directory(&staged)?, &guest_workdir)
                        .await?;
                    let transport = DynamicMcpTransport::MicrovmStdio {
                        vm_name: vm.clone(),
                        program: guest_program,
                        args: run.args.clone(),
                        workdir: Some(guest_workdir),
                        env: BTreeMap::new(),
                    };
                    let mount = {
                        let node = self.config.node.lock();
                        let (saved, _) = dynamic_mcp::update_registry(data_dir, |reg| {
                            ensure!(
                                reg.mounts.contains_key(&manifest.id) || reg.mounts.len() < MAX_MOUNTS,
                                "maximum number of dynamic MCP mounts ({MAX_MOUNTS}) reached"
                            );
                            validate_mount_tools(&node, reg, &manifest.id, &manifest.tools)?;
                            let mut mount = DynamicMcpMount {
                                id: manifest.id.clone(),
                                version: manifest.version.clone(),
                                description: manifest.description.clone(),
                                enabled,
                                transport: transport.clone(),
                                tools: manifest.tools.clone(),
                                digest: shenko_types::object::Digest("blake3:0".into()),
                                source_package_digest: Some(pkg_digest.clone()),
                                updated_at: chrono::Utc::now().to_rfc3339(),
                            };
                            mount.digest = mount.compute_digest()?;
                            record_published_tools(&mut reg.published, &manifest.id, &mount.tools);
                            reg.mounts.insert(manifest.id.clone(), mount.clone());
                            Ok(mount)
                        })?;
                        saved
                    };
                    self.config
                        .reconciler
                        .reconcile_now(Some(&mount.id))
                        .await?;
                    Ok((
                        json!({
                            "status": "ok",
                            "action": "install_package",
                            "execution_boundary": "microvm_confined",
                            "vm_name": vm,
                            "package_digest": pkg_digest,
                            "reconciled_live": true,
                            "mount": describe_mount(data_dir, &mount),
                        }),
                        true,
                    ))
                } else {
                    // Direct host package execution is ONLY permitted if host admin
                    // explicitly allowlisted the exact verified package digest.
                    ensure!(
                        dynamic_mcp::is_package_digest_admin_allowlisted(data_dir, &inspected_digest),
                        "host execution blocked: arbitrary plugin packages cannot run directly on the Shenko host; \
                         pass `vm_name` to install and run this package confined inside a MicroVM \
                         (or host admin may allowlist digest {} in plugins/dynamic-mcp/allowed-packages.json)",
                        inspected_digest.0
                    );
                    let installed = {
                        let mut node = self.config.node.lock();
                        package::install(&mut node, data_dir, &source, enabled)?
                    };
                    self.config.reconciler.reconcile_now(None).await?;
                    Ok((
                        json!({
                            "status": "ok",
                            "action": "install_package",
                            "execution_boundary": "host_admin_allowlisted",
                            "id": installed.package.manifest.id,
                            "version": installed.package.manifest.version,
                            "digest": installed.digest,
                            "enabled": installed.enabled,
                            "reconciled_live": true,
                        }),
                        true,
                    ))
                }
            }
            Input::Enable { id } => self.set_enabled_impl(&id, true).await,
            Input::Disable { id } => self.set_enabled_impl(&id, false).await,
            Input::Unmount { id } => {
                validate_mount_id(&id)?;
                let (removed, _) = dynamic_mcp::update_registry(data_dir, |reg| {
                    reg.mounts
                        .remove(&id)
                        .with_context(|| format!("dynamic MCP mount {id:?} is not registered"))
                })?;
                self.config
                    .reconciler
                    .reconcile_now(Some(&id))
                    .await?;
                Ok((
                    json!({
                        "status": "ok",
                        "action": "unmount",
                        "id": removed.id,
                        "unmounted": true,
                        "reconciled_live": true,
                    }),
                    true,
                ))
            }
            Input::Reload { id, rediscover } => {
                if let Some(target_id) = id {
                    validate_mount_id(&target_id)?;
                    if rediscover {
                        let existing = dynamic_mcp::load_registry(data_dir)?;
                        let current = existing
                            .mounts
                            .get(&target_id)
                            .with_context(|| format!("dynamic MCP mount {target_id:?} is not registered"))?
                            .clone();
                        let discovered = discover_mcp_tools(
                            data_dir,
                            &target_id,
                            &current.transport,
                            DISCOVER_TIMEOUT,
                        )
                        .await?;
                        let new_tools =
                            tools_from_discovery(&target_id, &discovered, None, &existing.published)?;
                        let updated = {
                            let node = self.config.node.lock();
                            let (saved, _) = dynamic_mcp::update_registry(data_dir, |reg| {
                                validate_mount_tools(&node, reg, &target_id, &new_tools)?;
                                let entry = reg
                                    .mounts
                                    .get_mut(&target_id)
                                    .with_context(|| format!("dynamic MCP mount {target_id:?} disappeared"))?;
                                entry.tools = new_tools.clone();
                                entry.updated_at = chrono::Utc::now().to_rfc3339();
                                entry.digest = entry.compute_digest()?;
                                let cloned = entry.clone();
                                record_published_tools(&mut reg.published, &target_id, &cloned.tools);
                                Ok(cloned)
                            })?;
                            saved
                        };
                        self.config
                            .reconciler
                            .reconcile_now(Some(&target_id))
                            .await?;
                        return Ok((
                            json!({
                                "status": "ok",
                                "action": "reload",
                                "rediscovered": true,
                                "reconciled_live": true,
                                "mount": describe_mount(data_dir, &updated),
                            }),
                            true,
                        ));
                    }
                    self.config
                        .reconciler
                        .reconcile_now(Some(&target_id))
                        .await?;
                    Ok((
                        json!({
                            "status": "ok",
                            "action": "reload",
                            "id": target_id,
                            "reconciled_live": true,
                        }),
                        true,
                    ))
                } else {
                    self.config
                        .reconciler
                        .reconcile_now(Some("*"))
                        .await?;
                    Ok((
                        json!({
                            "status": "ok",
                            "action": "reload",
                            "scope": "all",
                            "reconciled_live": true,
                        }),
                        true,
                    ))
                }
            }
            Input::ImportSkill {
                path,
                unit_id,
                version,
                enabled,
                update,
            } => {
                let catalog = self
                    .config
                    .cognition
                    .as_ref()
                    .context("cognition catalog is not wired for SKILL.md import")?;
                let result = import_standard_skill(
                    data_dir,
                    catalog,
                    &SkillImportRequest {
                        path,
                        unit_id,
                        version,
                        enabled,
                        update,
                    },
                )?;
                if let Some(cb) = &self.config.on_cognition_changed {
                    cb();
                }
                Ok((result, true))
            }
            Input::ToggleSkill { unit_id, enabled } => {
                let catalog = self
                    .config
                    .cognition
                    .as_ref()
                    .context("cognition catalog is not wired for skill toggle")?;
                let result = toggle_skill(catalog, &unit_id, enabled)?;
                if let Some(cb) = &self.config.on_cognition_changed {
                    cb();
                }
                Ok((result, true))
            }
        }
    }

    async fn set_enabled_impl(&self, id: &str, enabled: bool) -> Result<(Value, bool)> {
        let data_dir = &self.config.data_dir;
        let dyn_reg = dynamic_mcp::load_registry(data_dir)?;
        if dyn_reg.mounts.contains_key(id) {
            let (updated, _) = dynamic_mcp::update_registry(data_dir, |reg| {
                let mount = reg
                    .mounts
                    .get_mut(id)
                    .with_context(|| format!("dynamic MCP mount {id:?} not found"))?;
                mount.enabled = enabled;
                mount.updated_at = chrono::Utc::now().to_rfc3339();
                Ok(mount.clone())
            })?;
            self.config
                .reconciler
                .reconcile_now(Some(id))
                .await?;
            return Ok((
                json!({
                    "status": "ok",
                    "action": if enabled { "enable" } else { "disable" },
                    "target": "dynamic_mcp",
                    "reconciled_live": true,
                    "mount": describe_mount(data_dir, &updated),
                }),
                true,
            ));
        }

        // Otherwise check installed Node tool plugin packages.
        let installed = {
            let mut node = self.config.node.lock();
            package::set_enabled(&mut node, data_dir, id, enabled)?
        };
        self.config.reconciler.reconcile_now(None).await?;
        Ok((
            json!({
                "status": "ok",
                "action": if enabled { "enable" } else { "disable" },
                "target": "plugin_package",
                "id": installed.package.manifest.id,
                "version": installed.package.manifest.version,
                "enabled": installed.enabled,
                "reconciled_live": true,
            }),
            true,
        ))
    }

    async fn run(self: Arc<Self>, mut invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        ensure!(
            invocation.task.kind == KIND && invocation.task.definition_version == VERSION,
            "plugin.manage task identity mismatch"
        );
        let raw_input = std::mem::take(&mut invocation.input);
        let parsed: Result<Input> = serde_json::from_value(raw_input.clone())
            .context("invalid plugin.manage input JSON");
        let desc = Self::descriptor_static()?;
        let mut call = RecordedCall::prepare(
            &self.config.store,
            &invocation,
            &desc,
            &raw_input,
            json!({"data_dir": self.config.data_dir}),
            "live plugin/MCP registry state after reconciliation",
            "do not replay mutating mount actions automatically; inspect list first",
        )?;
        call.operation.input_schema_version = VERSION;
        if let Some(existing) = call.arm(&self.config.store, &invocation)? {
            return Ok(existing);
        }
        if invocation.cancellation.is_cancelled() || self.workers.stop.is_cancelled() {
            return call.observe(
                &self.config.store,
                json!({"status": "cancelled", "reason": "cancelled before execution"}),
                Some(OperationOutcome::Cancelled),
                EffectStatus::None,
                None,
            );
        }
        let input = match parsed {
            Ok(input) => input,
            Err(err) => {
                return call.observe(
                    &self.config.store,
                    json!({"status": "error", "reason": format!("{err:#}")}),
                    Some(OperationOutcome::Failed),
                    EffectStatus::None,
                    None,
                );
            }
        };
        match self.execute_action(input).await {
            Ok((value, mutated)) => call.observe(
                &self.config.store,
                value,
                Some(OperationOutcome::Succeeded),
                if mutated {
                    EffectStatus::Complete
                } else {
                    EffectStatus::None
                },
                Some(ObservationLevel::PostconditionVerified),
            ),
            Err(err) => call.observe(
                &self.config.store,
                json!({"status": "error", "reason": format!("{err:#}")}),
                Some(OperationOutcome::Failed),
                EffectStatus::None,
                None,
            ),
        }
    }
}

#[async_trait]
impl NativeTaskHandler for PluginManageHandler {
    fn joins_execution_on_cancel(&self) -> bool {
        true
    }

    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        Self::descriptor_static()
    }

    fn subject_calls_directly(&self) -> bool {
        true
    }

    fn shell_command(&self) -> Option<ShellCommand> {
        Some(ShellCommand {
            name: "plugin-manage".into(),
            positional: vec!["action".into()],
        })
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "list",
                        "mount_mcp",
                        "register",
                        "install_package",
                        "enable",
                        "disable",
                        "unmount",
                        "reload",
                        "import_skill",
                        "toggle_skill"
                    ]
                },
                "id": {"type": "string"},
                "transport": {"type": "string", "enum": ["microvm_stdio", "microvm_http"]},
                "vm_name": {"type": "string"},
                "program": {"type": "string"},
                "args": {"type": "array", "items": {"type": "string"}},
                "workdir": {"type": "string"},
                "env": {"type": "object", "additionalProperties": {"type": "string"}},
                "url": {"type": "string"},
                "headers": {"type": "object", "additionalProperties": {"type": "string"}},
                "path": {"type": "string"},
                "unit_id": {"type": "string"},
                "version": {"type": "string"},
                "description": {"type": "string"},
                "default_effect": {"type": "string", "enum": ["none", "external"]},
                "tools": {"type": "array"},
                "enabled": {"type": "boolean"},
                "update": {"type": "boolean"},
                "rediscover": {"type": "boolean"}
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
        let desc = Self::descriptor_static()?;
        Ok(vec![
            EffectContractBuilder::new(
                desc.implementation_ref.plugin_id,
                desc.implementation(),
                KIND,
                VERSION,
            )
            .resource("plugin_registry", "local_node_and_dynamic_mcp", ResourceAccess::ReadWrite)
            .action(EffectActionKind::Cancel)
            .idempotency(IdempotencyGuarantee::None)
            .external_effect(ExternalEffect {
                kind: "dynamic_plugin_mcp_lifecycle".into(),
                description: "Hot-mounts, toggles, reloads, or unmounts MicroVM-confined MCP servers, plugin packages, and SKILL.md cognition units".into(),
                reversible: true,
                compensation_possible: true,
            })
            .cancel(CancelContract {
                can_cancel_before_start: true,
                can_cancel_in_flight: false,
                cancel_confirms_stopped: false,
                may_have_partial_effect: true,
            })
            .checkpoint(CheckpointContract {
                capturable: vec!["dynamic MCP registry file and Node unit state".into()],
                excluded: vec!["live MicroVM MCP transport sessions".into()],
                coordinated: false,
                consistency: "local atomic registry file + Node authority".into(),
            })
            .lifecycle(LifecycleContract {
                on_upgrade: "reconcile active mounts against registry".into(),
                on_uninstall: "withdraw plugin.manage handler cleanly".into(),
                on_crash: "inspect list to verify committed registry state".into(),
                receipt_readable_after_removal: true,
            })
            .basis(GuaranteeBasis::ClaimOnly)
            .build(),
        ])
    }

    fn capabilities(&self) -> Vec<NativeCapabilityDeclaration> {
        vec![NativeCapabilityDeclaration {
            capability_id: KIND.into(),
            version: VERSION.to_string(),
            description: PROMPT.into(),
            usage: Some("Call directly or via `plugin-manage <action>` (list, mount_mcp, install_package, enable, disable, unmount, reload, import_skill, toggle_skill)".into()),
        }]
    }

    fn capability_usability(&self, _capability_id: &str) -> Option<CapabilityUsability> {
        Some(CapabilityUsability {
            applies_when: vec!["you want to mount/unmount a MicroVM MCP server, install a plugin package, or import a SKILL.md skill live".into()],
            does_not_apply_when: vec!["you try to run an arbitrary untrusted binary directly on the Shenko host".into()],
            limitations: vec!["untrusted MCP servers and plugin packages execute strictly inside a named MicroVM".into()],
            recovery: Some("run plugin.manage with action=list to inspect live mounts and last errors".into()),
        })
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        let handler = Arc::new(PluginManageHandler {
            config: self.config.clone(),
            workers: Workers::default(),
        });
        joined(self.workers.spawn(handler.run(invocation))?).await
    }

    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> Result<OperationRecord> {
        reconcile_original(&self.config.store, task, operation_id, KIND)
    }
}

/// Cordis plugin registering `plugin.manage/v1` into the live `NativeChildService`.
pub struct PluginManagePlugin;

impl Plugin for PluginManagePlugin {
    type Config = PluginManageConfig;
    type Input = PluginManageConfig;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("shenko-plugin-manage")
    }

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(NativeChildService::NAME)
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, config: &Self::Input) -> Result<(), Self::ApplyError> {
        let handler: Arc<dyn NativeTaskHandler> = Arc::new(PluginManageHandler::new(config.clone()));
        NativeTaskHandlerPlugin.apply(ctx, &handler).await
    }
}
