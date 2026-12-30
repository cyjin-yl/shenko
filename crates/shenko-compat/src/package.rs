//! Tool plugin packages: a directory with `plugin.json` and the files it runs.
//!
//! A package is copied to `<data-dir>/plugins/<id>/<content digest>/`. The Node
//! unit `plugin.<id>` holds the manifest and the digest of every file, and
//! decides which version is current and whether it is enabled. This module
//! reads and writes those facts. It never starts a process.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write as _};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_kernel::task::ShellCommand;
use shenko_node::{
    InstalledUnitFact, Node, UNIT_SCHEMA, UnitDescriptor, UnitExport, UnitKind, UnitPackage,
    UnitRequest,
};
use shenko_types::{ids::EntityId, object::Digest};

pub const MANIFEST_SCHEMA: &str = "shenko.plugin.v1";
pub const BROWSER_ENGINE_FILE: &str = "browser-engine.json";
const PACKAGE_SCHEMA: &str = "shenko.plugin-package.v1";
const UNIT_PREFIX: &str = "plugin.";
const MAX_FILES: usize = 4096;
const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
/// First parts of tool names that belong to Shenko itself.
const RESERVED: &[&str] = &[
    "awareness", "browser", "capability", "claude", "cognition", "compat", "computer", "config",
    "contact", "context", "dnd", "document", "encounter", "errors", "history", "host", "issue", "media", "memory",
    "message", "model", "napcat", "native", "net", "node", "omp", "person", "playground", "plugin",
    "pma", "repl", "research", "retention", "seat", "self", "shenko", "ssh", "subject", "tmux",
    "tools", "update", "version", "wasi", "workspace",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: String,
    pub id: String,
    pub version: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<Run>,
    #[serde(default)]
    pub tools: Vec<Tool>,
    #[serde(default)]
    pub provides: Provides,
}

impl Manifest {
    /// True when the package declares a host process to execute tools,
    /// a browser engine, or a lens page. Cognition-only packs omit `run`.
    pub fn has_process(&self) -> bool {
        self.run.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    /// An absolute path, or a path inside the package.
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Names of host environment variables the process receives.
    #[serde(default)]
    pub env: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tool {
    pub kind: String,
    pub version: u32,
    pub mcp_tool: String,
    /// The text a child reads. It must show the exact JSON input.
    pub description: String,
    pub input_schema: Value,
    pub effect: Effect,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<ShellCommand>,
}

fn default_timeout() -> u64 {
    60
}

impl Tool {
    /// What a child was told about this tool. Two packages may only publish the
    /// same kind and version when all of this is the same.
    fn published(&self) -> (&str, &Value, Effect, Option<&ShellCommand>) {
        (&self.description, &self.input_schema, self.effect, self.command.as_ref())
    }

    pub fn check_input(&self, input: &Value) -> Result<serde_json::Map<String, Value>> {
        let schema = jsonschema::validator_for(&self.input_schema).map_err(|error| anyhow!("{error}"))?;
        schema.validate(input).map_err(|error| anyhow!("the input does not fit the tool: {error}"))?;
        input.as_object().cloned().context("the input must be a JSON object")
    }

    fn property(&self, name: &str) -> bool {
        self.input_schema["properties"].get(name).is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// The call changes nothing outside the plugin, so a lost answer is a failure.
    None,
    /// The call can change something outside, so a lost answer stays unknown.
    External,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provides {
    #[serde(default)]
    pub browser_engine: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub senses: Vec<SenseTool>,
    /// Awareness, perception or skill units that come with the plugin, as
    /// package paths of their Markdown files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cognition: Vec<String>,
    /// A page beside the conversation, for the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens: Option<LensPage>,
}

/// The host calls the MCP tool with `{"locale": "zh-CN"}` while the page is
/// open. The structured answer is `{"nodes": [...]}` in the vocabulary of a
/// semantic document. No child and no subject is offered this tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LensPage {
    pub title: String,
    pub mcp_tool: String,
}

/// A tool that perceives received media before the message reaches the subject.
/// The host calls it with `{"source": <object number>}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SenseTool {
    pub tool: String,
    /// Media types such as `image/gif` or `video/*`.
    pub media: Vec<String>,
}

impl SenseTool {
    pub fn takes(&self, media_type: &str) -> bool {
        self.media.iter().any(|media| match media.strip_suffix('*') {
            Some(family) => media_type.starts_with(family),
            None => media == media_type,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageFile {
    pub digest: Digest,
    pub bytes: u64,
    pub executable: bool,
}

/// The Node unit artifact. Its digest is the content digest of the package.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Package {
    schema: String,
    pub manifest: Manifest,
    pub files: BTreeMap<String, PackageFile>,
}

/// One version the Node knows.
#[derive(Debug, Clone)]
pub struct InstalledPackage {
    pub package: Package,
    pub digest: Digest,
    /// The exact unit artifact bytes behind `digest`.
    pub artifact: Vec<u8>,
    /// True for the current version of an enabled plugin.
    pub enabled: bool,
}

/// A version whose Node record this Shenko cannot read, for example one that a
/// newer Shenko installed.
#[derive(Debug, Clone, Serialize)]
pub struct UnreadablePackage {
    pub id: String,
    pub version: String,
    pub digest: Digest,
    pub enabled: bool,
    pub error: String,
}

/// Where one enabled plugin announces its browser. The file is absent until the
/// plugin has a browser ready.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrowserEngineFile {
    pub plugin_id: String,
    pub path: PathBuf,
}

/// What the running host last wrote about one plugin process.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessStatus {
    pub state: String,
    pub version: String,
    pub digest: String,
    pub pid: Option<u32>,
    /// Failed starts and exits in a row without an answered call or a minute of running.
    pub failures: u32,
    pub last_error: Option<String>,
    pub updated_at: String,
}

pub fn plugin_dir(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join("plugins").join(id)
}

/// `SHENKO_PLUGIN_DATA` of one plugin. Updates and removal keep it.
pub fn plugin_data_dir(data_dir: &Path, id: &str) -> PathBuf {
    plugin_dir(data_dir, id).join("data")
}

pub fn stderr_log(data_dir: &Path, id: &str) -> PathBuf {
    plugin_dir(data_dir, id).join("stderr.log")
}

fn status_file(data_dir: &Path, id: &str) -> PathBuf {
    plugin_dir(data_dir, id).join("status.json")
}

fn unit_id(id: &str) -> String {
    format!("{UNIT_PREFIX}{id}")
}

fn word(text: &str, extra: &[char]) -> bool {
    text.len() <= 64
        && text.starts_with(|c: char| c.is_ascii_lowercase())
        && text.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || extra.contains(&c))
}

fn valid_id(id: &str) -> bool {
    word(id, &['-'])
}

/// Whether `id` is a valid plugin or dynamic mount identifier.
pub fn is_valid_id(id: &str) -> bool {
    valid_id(id)
}

/// Whether `namespace` is reserved for Shenko's own built-in tools.
pub fn is_reserved_namespace(namespace: &str) -> bool {
    RESERVED.contains(&namespace)
}

/// Whether `kind` is a syntactically valid `<namespace>.<name>` tool kind.
pub fn is_valid_tool_kind(kind: &str) -> bool {
    word(kind, &['.', '_']) && kind.contains('.') && kind.split('.').all(|part| !part.is_empty())
}

impl Manifest {
    pub fn validate(&self, files: &BTreeMap<String, PackageFile>) -> Result<()> {
        ensure!(self.schema == MANIFEST_SCHEMA, "plugin.json schema must be {MANIFEST_SCHEMA}");
        ensure!(valid_id(&self.id), "plugin id must be lowercase letters, digits and '-'");
        ensure!(
            !self.version.is_empty()
                && self.version.len() <= 64
                && self.version.chars().all(|c| c.is_ascii_alphanumeric() || ".-+".contains(c)),
            "invalid plugin version"
        );
        ensure!(
            !self.description.trim().is_empty() && self.description.len() <= 2048,
            "plugin description must be 1 to 2048 bytes"
        );
        let needs_process = !self.tools.is_empty()
            || self.provides.browser_engine
            || self.provides.lens.is_some();
        ensure!(
            needs_process || !self.provides.cognition.is_empty(),
            "a plugin must declare a tool, provide browser_engine, or provide cognition"
        );
        if needs_process {
            ensure!(
                self.run.is_some(),
                "a plugin with tools, browser_engine, or a lens must declare run"
            );
        }
        if let Some(run) = &self.run {
            ensure!(
                run.args.len() <= 64
                    && run.args.iter().all(|arg| arg.len() <= 4096 && !arg.contains('\0')),
                "invalid run.args"
            );
            for name in &run.env {
                ensure!(
                    !name.is_empty() && !name.contains(['=', '\0']) && name != "SHENKO_PLUGIN_DATA",
                    "invalid name in run.env"
                );
            }
            if !Path::new(&run.program).is_absolute() {
                ensure!(
                    files.get(&run.program).is_some_and(|file| file.executable),
                    "run.program {} is not an executable file of the package",
                    run.program
                );
            }
        }
        ensure!(self.tools.len() <= 64, "a plugin can declare at most 64 tools");
        let mut kinds = BTreeSet::new();
        let mut commands = BTreeSet::new();
        for tool in &self.tools {
            let kind = &tool.kind;
            ensure!(
                word(kind, &['.', '_']) && kind.contains('.') && kind.split('.').all(|part| !part.is_empty()),
                "tool kind {kind:?} must look like web.search"
            );
            ensure!(
                !RESERVED.contains(&kind.split('.').next().unwrap_or_default())
                    || (kind == "browser.engine" && self.provides.browser_engine),
                "tool kind {kind} uses a name that belongs to Shenko"
            );
            ensure!(kinds.insert(kind), "tool kind {kind} is declared twice");
            ensure!(tool.version > 0 && !tool.mcp_tool.is_empty(), "{kind}: version and mcp_tool are required");
            ensure!((1..=600).contains(&tool.timeout_secs), "{kind}: timeout_secs must be 1 to 600");
            ensure!(
                !tool.description.trim().is_empty() && tool.description.len() <= 6144,
                "{kind}: description must be 1 to 6144 bytes"
            );
            ensure!(tool.input_schema["type"] == "object", "{kind}: input_schema must describe an object");
            jsonschema::validator_for(&tool.input_schema).map_err(|error| anyhow!("{kind}: invalid input_schema: {error}"))?;
            // A child reads only the description, so it must name every field it has to send.
            for field in tool.input_schema["required"].as_array().into_iter().flatten() {
                let field = field.as_str().with_context(|| format!("{kind}: invalid required list"))?;
                ensure!(
                    tool.property(field) && tool.description.contains(&format!("\"{field}\"")),
                    "{kind}: required field {field:?} must be in properties and in the JSON shape of the description"
                );
            }
            if let Some(command) = &tool.command {
                command.validate().with_context(|| kind.clone())?;
                ensure!(commands.insert(&command.name), "command {} is declared twice", command.name);
                for field in &command.positional {
                    ensure!(tool.property(field), "{kind}: positional {field} is not an input property");
                }
            }
        }
        for sense in &self.provides.senses {
            let tool = self.tools.iter().find(|tool| tool.kind == sense.tool)
                .with_context(|| format!("the sense {} is not a tool of this plugin", sense.tool))?;
            ensure!(tool.effect == Effect::None && tool.input_schema["properties"]["source"]["format"] == "shenko-object",
                "{}: a sense has no effect and takes a stored object as \"source\"", sense.tool);
            ensure!(!sense.media.is_empty() && sense.media.iter().all(|media| media.split('/').count() == 2 && !media.starts_with('*')),
                "{}: media must be types such as image/gif or video/*", sense.tool);
        }
        if let Some(lens) = &self.provides.lens {
            ensure!(!lens.title.trim().is_empty() && lens.title.chars().count() <= 24, "the title of a lens must be 1 to 24 characters");
            ensure!(!lens.mcp_tool.is_empty() && self.tools.iter().all(|tool| tool.mcp_tool != lens.mcp_tool),
                "a lens needs an MCP tool of its own");
        }
        let mut cognition_paths = BTreeSet::new();
        for path in &self.provides.cognition {
            ensure!(path.ends_with(".md") && files.contains_key(path), "{path} is not a Markdown file of the package");
            ensure!(cognition_paths.insert(path), "cognition path {path} is declared twice");
        }
        Ok(())
    }
}

impl Package {
    fn decode(bytes: &[u8]) -> Result<Self> {
        let package: Self = serde_json::from_slice(bytes).context("plugin unit is not a package record")?;
        ensure!(package.schema == PACKAGE_SCHEMA, "unsupported plugin package record");
        Ok(package)
    }
}

impl InstalledPackage {
    pub fn directory(&self, data_dir: &Path) -> Result<PathBuf> {
        let hex = self.digest.canonical_blake3_hex().context("plugin digest is not canonical")?;
        Ok(plugin_dir(data_dir, &self.package.manifest.id).join(hex))
    }

    /// Compare the directory with the recorded file list. Python writes
    /// `__pycache__` beside its sources; those directories are deleted first.
    /// Any other difference is an error.
    pub fn verify(&self, data_dir: &Path) -> Result<PathBuf> {
        let root = self.directory(data_dir)?;
        ensure!(root.is_dir(), "the files of {} {} are not on this device; install the package here",
            self.package.manifest.id, self.package.manifest.version);
        let mut seen = 0;
        let mut directories = vec![(root.clone(), String::new())];
        while let Some((directory, prefix)) = directories.pop() {
            for entry in std::fs::read_dir(&directory)? {
                let entry = entry?;
                let name = entry.file_name().into_string().ok().context("a package file name is not UTF-8")?;
                let path = format!("{prefix}{name}");
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    if name == "__pycache__" {
                        std::fs::remove_dir_all(entry.path())?;
                    } else {
                        directories.push((entry.path(), format!("{path}/")));
                    }
                    continue;
                }
                let expected = self.package.files.get(&path).filter(|_| kind.is_file())
                    .with_context(|| format!("installed plugin has an unexpected file {path}"))?;
                let mut file = std::fs::File::open(entry.path())?;
                let found = PackageFile { digest: file_digest(&mut file)?, bytes: file.metadata()?.len(),
                    executable: executable(&file.metadata()?) };
                ensure!(found == *expected, "installed plugin file {path} was changed");
                seen += 1;
            }
        }
        ensure!(seen == self.package.files.len(), "installed plugin files are missing");
        Ok(root)
    }
}

fn file_digest(file: &mut impl Read) -> Result<Digest> {
    let mut hash = blake3::Hasher::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(Digest(format!("blake3:{}", hash.finalize())));
        }
        hash.update(&buffer[..read]);
    }
}

#[cfg(unix)]
fn executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.permissions().mode() & 0o111 != 0
}
#[cfg(not(unix))]
fn executable(_metadata: &std::fs::Metadata) -> bool {
    true
}

/// A new directory that receives package files and is deleted unless renamed.
struct Staging {
    root: PathBuf,
    files: BTreeMap<String, PackageFile>,
    remaining: u64,
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Staging {
    fn new(plugins: &Path) -> Result<Self> {
        let root = plugins.join(format!(".staging-{}", EntityId::new()));
        std::fs::create_dir_all(&root)?;
        Ok(Self { root, files: BTreeMap::new(), remaining: MAX_PACKAGE_BYTES })
    }

    fn add(&mut self, path: &str, executable: bool, source: impl Read) -> Result<()> {
        ensure!(self.files.len() < MAX_FILES, "a plugin package can hold at most {MAX_FILES} files");
        let target = self.root.join(path);
        std::fs::create_dir_all(target.parent().context("package file has no parent")?)?;
        // create_new: a path that appears twice in an archive is refused.
        let mut file = std::fs::File::create_new(&target).with_context(|| format!("write package file {path}"))?;
        let bytes = std::io::copy(&mut source.take(self.remaining + 1), &mut file)?;
        self.remaining = self.remaining.checked_sub(bytes)
            .with_context(|| format!("a plugin package can hold at most {MAX_PACKAGE_BYTES} bytes"))?;
        file.flush()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(if executable { 0o555 } else { 0o444 }))?;
        }
        file.sync_all()?;
        let digest = file_digest(&mut std::fs::File::open(&target)?)?;
        #[cfg(not(unix))]
        let executable = { let _ = executable; true };
        self.files.insert(path.to_owned(), PackageFile { digest, bytes, executable });
        Ok(())
    }

    fn copy_directory(&mut self, source: &Path) -> Result<()> {
        let mut directories = vec![(source.to_path_buf(), String::new())];
        while let Some((directory, prefix)) = directories.pop() {
            for entry in std::fs::read_dir(&directory)? {
                let entry = entry?;
                let name = entry.file_name().into_string().ok().context("a package file name is not UTF-8")?;
                let path = format!("{prefix}{name}");
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    if name != "__pycache__" && name != ".git" {
                        directories.push((entry.path(), format!("{path}/")));
                    }
                    continue;
                }
                ensure!(kind.is_file(), "{path} is a link or a special file; a package can hold only regular files");
                let file = std::fs::File::open(entry.path())?;
                self.add(&path, executable(&file.metadata()?), file)?;
            }
        }
        Ok(())
    }

    fn extract(&mut self, archive: &Path) -> Result<()> {
        let file = std::fs::File::open(archive)?;
        // Bounds headers and skipped entries as well as file contents.
        let bytes = flate2::read::GzDecoder::new(file).take(2 * MAX_PACKAGE_BYTES);
        for entry in tar::Archive::new(bytes).entries()? {
            let entry = entry?;
            let kind = entry.header().entry_type();
            if matches!(kind, tar::EntryType::XGlobalHeader) {
                continue;
            }
            let path = entry.path()?.into_owned();
            let mut parts = Vec::new();
            for part in path.components() {
                match part {
                    Component::Normal(part) => parts.push(part.to_str().context("a package file name is not UTF-8")?),
                    Component::CurDir => {}
                    _ => bail!("archive entry {} leaves the package", path.display()),
                }
            }
            if kind.is_dir() || parts.contains(&"__pycache__") {
                continue;
            }
            ensure!(kind.is_file() && !parts.is_empty(),
                "archive entry {} is a link or a special file; a package can hold only regular files", path.display());
            let executable = entry.header().mode()? & 0o111 != 0;
            self.add(&parts.join("/"), executable, entry)?;
        }
        Ok(())
    }

    /// Archives usually hold one top directory. Returns the package root.
    fn package_root(&mut self) -> Result<PathBuf> {
        if self.files.contains_key("plugin.json") {
            return Ok(self.root.clone());
        }
        let top = self.files.keys().next().and_then(|path| path.split_once('/')).map(|(top, _)| format!("{top}/"))
            .context("the package has no plugin.json")?;
        ensure!(
            self.files.contains_key(&format!("{top}plugin.json")) && self.files.keys().all(|path| path.starts_with(&top)),
            "the package has no plugin.json"
        );
        self.files = std::mem::take(&mut self.files).into_iter()
            .map(|(path, file)| (path[top.len()..].to_owned(), file)).collect();
        Ok(self.root.join(top))
    }
}

fn decode_fact(node: &Node, fact: &InstalledUnitFact) -> Result<InstalledPackage> {
    let artifact = node.unit_object_bytes(&fact.artifact_digest)?;
    Ok(InstalledPackage {
        package: Package::decode(&artifact).with_context(|| format!("read {}", fact.unit_id))?,
        digest: fact.artifact_digest.clone(),
        artifact,
        enabled: fact.enabled,
    })
}

fn plugin_facts(node: &Node) -> Result<Vec<InstalledUnitFact>> {
    let mut facts = node.installed_unit_facts()?;
    facts.retain(|fact| fact.descriptor.config["plugin"]["schema"] == PACKAGE_SCHEMA);
    Ok(facts)
}

fn decode_facts(node: &Node, facts: &[InstalledUnitFact]) -> (Vec<InstalledPackage>, Vec<UnreadablePackage>) {
    let (mut packages, mut unreadable) = (Vec::new(), Vec::new());
    for fact in facts {
        match decode_fact(node, fact) {
            Ok(package) => packages.push(package),
            Err(error) => unreadable.push(UnreadablePackage {
                id: fact.unit_id.trim_start_matches(UNIT_PREFIX).into(), version: fact.revision.clone(),
                digest: fact.artifact_digest.clone(), enabled: fact.enabled, error: format!("{error:#}"),
            }),
        }
    }
    (packages, unreadable)
}

/// The current version of every installed plugin, and those that cannot be read.
pub fn installed_packages(node: &Node) -> Result<(Vec<InstalledPackage>, Vec<UnreadablePackage>)> {
    Ok(decode_facts(node, &plugin_facts(node)?))
}

/// The same for the current and the kept previous version.
pub fn retained_packages(node: &Node) -> Result<(Vec<InstalledPackage>, Vec<UnreadablePackage>)> {
    let mut facts = Vec::new();
    for current in plugin_facts(node)? { facts.extend(node.retained_unit_facts(&current.unit_id)?); }
    Ok(decode_facts(node, &facts))
}

pub fn installed_package(node: &Node, id: &str) -> Result<InstalledPackage> {
    let fact = node.installed_unit_fact(&unit_id(id))?.with_context(|| format!("plugin {id} is not installed"))?;
    decode_fact(node, &fact)
}

/// The announcement file of every enabled plugin that provides a browser.
pub fn browser_engine_files(node: &Node, data_dir: &Path) -> Result<Vec<BrowserEngineFile>> {
    Ok(installed_packages(node)?.0.into_iter()
        .filter(|installed| installed.enabled && installed.package.manifest.provides.browser_engine)
        .map(|installed| {
            let plugin_id = installed.package.manifest.id;
            BrowserEngineFile { path: plugin_data_dir(data_dir, &plugin_id).join(BROWSER_ENGINE_FILE), plugin_id }
        })
        .collect())
}

/// Refuse a package that would take a name from the current version of another plugin.
fn check_names(node: &Node, new: &Manifest) -> Result<()> {
    for other in installed_packages(node)?.0.into_iter().map(|installed| installed.package.manifest)
        .filter(|other| other.id != new.id)
    {
        for tool in &new.tools {
            ensure!(other.tools.iter().all(|taken| taken.kind != tool.kind),
                "tool kind {} is already used by plugin {}", tool.kind, other.id);
            if let Some(command) = &tool.command {
                ensure!(other.tools.iter().filter_map(|taken| taken.command.as_ref()).all(|taken| taken.name != command.name),
                    "command {} is already used by plugin {}", command.name, other.id);
            }
        }
    }
    Ok(())
}

/// Refuse a package that changes a tool some child may still hold under the
/// same kind and version. The plugin directories on disk also name plugins that
/// were removed. No child of this Shenko holds a tool from a record it cannot read.
fn check_published(node: &Node, data_dir: &Path, new: &Manifest) -> Result<()> {
    for entry in std::fs::read_dir(data_dir.join("plugins"))? {
        let Some(id) = entry?.file_name().to_str().filter(|id| valid_id(id)).map(unit_id) else { continue };
        let mut digests = node.retained_unit_facts(&id)?.into_iter().map(|fact| fact.artifact_digest).collect::<BTreeSet<_>>();
        digests.extend(node.removed_unit_facts(&id)?.into_iter().map(|fact| fact.artifact_digest));
        for digest in digests {
            let Ok(Package { manifest: old, .. }) = Package::decode(&node.unit_object_bytes(&digest)?) else { continue };
            for tool in &new.tools {
                ensure!(
                    old.tools.iter().all(|published| published.kind != tool.kind || published.version != tool.version
                        || published.published() == tool.published()),
                    "tool {} version {} was already published by {} {} with a different description, schema, effect or \
                     command; give the changed tool a higher version",
                    tool.kind, tool.version, old.id, old.version
                );
            }
        }
    }
    Ok(())
}

/// Holds off every other install, rollback and removal, and deletes package
/// files that an interrupted one left without a Node record.
fn change_files(node: &Node, data_dir: &Path) -> Result<std::fs::File> {
    let plugins = data_dir.join("plugins");
    std::fs::create_dir_all(&plugins)?;
    let lock = std::fs::File::create(plugins.join(".lock"))?;
    lock.lock()?;
    for entry in std::fs::read_dir(&plugins)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(".staging-") { std::fs::remove_dir_all(entry.path())?; }
        if !valid_id(name) || !entry.file_type()?.is_dir() { continue }
        let kept = node.retained_unit_facts(&unit_id(name))?;
        for files in std::fs::read_dir(entry.path())? {
            let files = files?;
            let hex = files.file_name();
            let Some(hex) = hex.to_str().filter(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())) else { continue };
            if kept.iter().all(|fact| fact.artifact_digest.canonical_blake3_hex() != Some(hex)) {
                std::fs::remove_dir_all(files.path())?;
            }
        }
    }
    Ok(lock)
}

/// Validate a plugin package directory or `.tar.gz` archive and keep it at
/// `<data_dir>/plugins/dynamic-mcp/packages/<id>/<digest>/`, to be copied into
/// a VM. Nothing of it is executed on the host.
///
/// Reuses the exact `Staging` and `Manifest::validate` invariants (no symlinks,
/// no special files, bounded file count and bytes, reserved namespaces, shell
/// command names, JSON schema validation). Returns `(manifest, digest, host_dir, guest_dir)`.
pub fn stage_microvm_package(
    data_dir: &Path,
    source: &Path,
) -> Result<(Manifest, Digest, PathBuf, String)> {
    let shared_root = data_dir.join("plugins/dynamic-mcp/packages");
    std::fs::create_dir_all(&shared_root)?;
    let mut staging = Staging::new(&shared_root)?;
    if source.is_dir() {
        staging.copy_directory(source)?;
    } else {
        let name = source.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        ensure!(name.ends_with(".tar.gz") || name.ends_with(".tgz"), "a plugin is a directory or a .tar.gz file");
        staging.extract(source).with_context(|| format!("read {}", source.display()))?;
    }
    let root = staging.package_root()?;
    ensure!(staging.files["plugin.json"].bytes <= MAX_MANIFEST_BYTES, "plugin.json is too large");
    let manifest: Manifest = serde_json::from_slice(&std::fs::read(root.join("plugin.json"))?).context("read plugin.json")?;
    manifest.validate(&staging.files)?;
    let id = manifest.id.clone();
    let package = Package { schema: PACKAGE_SCHEMA.into(), manifest: manifest.clone(), files: staging.files.clone() };
    let artifact = serde_json::to_vec(&package)?;
    let digest = Digest::blake3(&artifact);
    let hex = digest.canonical_blake3_hex().context("staged package digest is not canonical")?;
    let target = shared_root.join(&id).join(hex);
    if !target.is_dir() {
        std::fs::create_dir_all(shared_root.join(&id))?;
        std::fs::rename(&root, &target)?;
        #[cfg(unix)]
        if let Ok(dir) = std::fs::File::open(shared_root.join(&id)) {
            let _ = dir.sync_all();
        }
    }
    let guest_workdir = format!("/workspace/.shenko-packages/{id}/{hex}");
    Ok((manifest, digest, target, guest_workdir))
}

/// A staged package as one tar stream, for a VM that shares no folder with us.
pub fn pack_directory(directory: &Path) -> Result<Vec<u8>> {
    let mut archive = tar::Builder::new(Vec::new());
    archive.append_dir_all(".", directory)?;
    Ok(archive.into_inner()?)
}

/// Inspect a plugin package without installing it, returning its validated
/// manifest and content digest. Used to verify host-admin digest allowlists.
pub fn inspect_package_digest(data_dir: &Path, source: &Path) -> Result<(Manifest, Digest)> {
    let plugins = data_dir.join("plugins");
    std::fs::create_dir_all(&plugins)?;
    let mut staging = Staging::new(&plugins)?;
    if source.is_dir() {
        staging.copy_directory(source)?;
    } else {
        let name = source.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        ensure!(name.ends_with(".tar.gz") || name.ends_with(".tgz"), "a plugin is a directory or a .tar.gz file");
        staging.extract(source).with_context(|| format!("read {}", source.display()))?;
    }
    let root = staging.package_root()?;
    ensure!(staging.files["plugin.json"].bytes <= MAX_MANIFEST_BYTES, "plugin.json is too large");
    let manifest: Manifest = serde_json::from_slice(&std::fs::read(root.join("plugin.json"))?).context("read plugin.json")?;
    manifest.validate(&staging.files)?;
    let package = Package { schema: PACKAGE_SCHEMA.into(), manifest: manifest.clone(), files: staging.files.clone() };
    let digest = Digest::blake3(&serde_json::to_vec(&package)?);
    Ok((manifest, digest))
}

/// Install or update from a directory or a `.tar.gz` file. The version before
/// this one is kept for rollback; older ones are deleted.
pub fn install(node: &mut Node, data_dir: &Path, source: &Path, enable: bool) -> Result<InstalledPackage> {
    let plugins = data_dir.join("plugins");
    let _lock = change_files(node, data_dir)?;
    let mut staging = Staging::new(&plugins)?;
    if source.is_dir() {
        staging.copy_directory(source)?;
    } else {
        let name = source.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        ensure!(name.ends_with(".tar.gz") || name.ends_with(".tgz"), "a plugin is a directory or a .tar.gz file");
        staging.extract(source).with_context(|| format!("read {}", source.display()))?;
    }
    let root = staging.package_root()?;
    ensure!(staging.files["plugin.json"].bytes <= MAX_MANIFEST_BYTES, "plugin.json is too large");
    let manifest: Manifest = serde_json::from_slice(&std::fs::read(root.join("plugin.json"))?).context("read plugin.json")?;
    manifest.validate(&staging.files)?;
    check_names(node, &manifest)?;
    check_published(node, data_dir, &manifest)?;

    let (id, version) = (manifest.id.clone(), manifest.version.clone());
    let package = Package { schema: PACKAGE_SCHEMA.into(), manifest, files: staging.files.clone() };
    let artifact = serde_json::to_vec(&package)?;
    let digest = Digest::blake3(&artifact);
    let unit = unit_id(&id);
    let retained = node.retained_unit_facts(&unit)?;
    ensure!(
        retained.iter().all(|fact| fact.revision != version || fact.artifact_digest == digest),
        "plugin {id} {version} is already installed with different files; give the changed package a new version"
    );
    let previous = retained.iter().find(|fact| fact.current).map(|fact| fact.artifact_digest.clone());
    let installed = InstalledPackage { package, digest: digest.clone(), artifact: artifact.clone(), enabled: false };
    if installed.verify(data_dir).is_err() {
        let target = installed.directory(data_dir)?;
        std::fs::create_dir_all(plugin_dir(data_dir, &id))?;
        if target.exists() {
            std::fs::remove_dir_all(&target)?;
        }
        std::fs::rename(&root, &target)?;
        #[cfg(unix)]
        std::fs::File::open(plugin_dir(data_dir, &id))?.sync_all()?;
    }

    node.handle_unit_request(UnitRequest::Import {
        export: UnitExport {
            schema: UNIT_SCHEMA, root_unit_id: unit.clone(), root_revision: Some(version.clone()),
            root_artifact_digest: Some(digest.clone()), origin_node: None, enabled: false,
            packages: vec![UnitPackage {
                unit: UnitDescriptor {
                    unit_id: unit.clone(), kind: UnitKind::Code, revision: version.clone(), artifact_digest: digest.clone(),
                    provides: installed
                        .package
                        .manifest
                        .tools
                        .iter()
                        .map(|tool| format!("tool:{}", tool.kind))
                        .chain(
                            installed
                                .package
                                .manifest
                                .provides
                                .cognition
                                .iter()
                                .map(|path| format!("cognition:{path}")),
                        )
                        .collect(),
                    dependencies: Vec::new(), applicability: None, config: json!({"plugin": {"schema": PACKAGE_SCHEMA}}),
                },
                artifact_base64: STANDARD.encode(&artifact), evidence: Vec::new(), resolved_dependencies: None,
            }],
        },
        package_root: data_dir.join("plugin-units").to_string_lossy().into_owned(),
        // An update stays enabled or disabled as it was.
        enable: None,
    })?;
    // Importing a version the Node still holds does not select it again.
    if node.installed_unit_fact(&unit)?.is_none_or(|fact| fact.artifact_digest != digest) {
        node.handle_unit_request(UnitRequest::RollbackVersion { unit_id: unit.clone(), revision: version, artifact_digest: digest.clone() })?;
    }
    if enable {
        node.handle_unit_request(UnitRequest::SetEnabled { unit_id: unit, enabled: true })?;
    }
    if previous.as_ref().is_some_and(|previous| *previous != digest) {
        for old in retained.iter().filter(|fact| fact.artifact_digest != digest && Some(&fact.artifact_digest) != previous.as_ref()) {
            withdraw(node, data_dir, &id, old, "replaced by a newer plugin version")?;
        }
    }
    installed_package(node, &id)
}

fn withdraw(node: &mut Node, data_dir: &Path, id: &str, fact: &InstalledUnitFact, reason: &str) -> Result<()> {
    node.handle_unit_request(UnitRequest::Uninstall {
        unit_id: fact.unit_id.clone(), revision: fact.revision.clone(),
        artifact_digest: Some(fact.artifact_digest.clone()), reason: reason.into(), activate: None,
    })?;
    if let Some(hex) = fact.artifact_digest.canonical_blake3_hex() {
        let files = plugin_dir(data_dir, id).join(hex);
        if files.exists() {
            std::fs::remove_dir_all(files)?;
        }
    }
    Ok(())
}

pub fn set_enabled(node: &mut Node, data_dir: &Path, id: &str, enabled: bool) -> Result<InstalledPackage> {
    let installed = installed_package(node, id)?;
    if enabled {
        installed.verify(data_dir)?;
    }
    node.handle_unit_request(UnitRequest::SetEnabled { unit_id: unit_id(id), enabled })?;
    installed_package(node, id)
}

/// Make the kept previous version current. A second rollback goes forward again.
pub fn rollback(node: &mut Node, data_dir: &Path, id: &str) -> Result<InstalledPackage> {
    let _lock = change_files(node, data_dir)?;
    let fact = node.retained_unit_facts(&unit_id(id))?.into_iter().find(|fact| !fact.current)
        .with_context(|| format!("plugin {id} has no previous version"))?;
    let previous = decode_fact(node, &fact)?;
    previous.verify(data_dir)?;
    // Another plugin may have taken a name since.
    check_names(node, &previous.package.manifest)?;
    node.handle_unit_request(UnitRequest::RollbackVersion {
        unit_id: fact.unit_id, revision: fact.revision, artifact_digest: fact.artifact_digest,
    })?;
    installed_package(node, id)
}

/// Remove every version. The plugin's own data directory stays.
pub fn remove(node: &mut Node, data_dir: &Path, id: &str) -> Result<()> {
    let _lock = change_files(node, data_dir)?;
    let mut facts = node.retained_unit_facts(&unit_id(id))?;
    // The current version goes last, so that no other one is selected meanwhile.
    facts.sort_by_key(|fact| fact.current);
    ensure!(!facts.is_empty(), "plugin {id} is not installed");
    for fact in facts {
        withdraw(node, data_dir, id, &fact, "removed by the owner")?;
    }
    Ok(())
}

/// Replace one small file so that a reader never sees half of it.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let temporary = path.with_extension(format!("tmp-{}", EntityId::new()));
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

pub fn write_status(data_dir: &Path, id: &str, status: &ProcessStatus) -> Result<()> {
    std::fs::create_dir_all(plugin_dir(data_dir, id))?;
    write_atomic(&status_file(data_dir, id), &serde_json::to_vec_pretty(status)?)
}

pub fn read_status(data_dir: &Path, id: &str) -> Option<ProcessStatus> {
    serde_json::from_slice(&std::fs::read(status_file(data_dir, id)).ok()?).ok()
}

/// Whether the process in a status file still runs.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn still_running(data_dir: &Path, id: &str, status: &ProcessStatus) -> bool {
    status.pid.is_some_and(|pid| belongs_to(data_dir, id, pid))
}

/// Whether any process of the group in a status file still runs. The plugin's
/// own process leads the group and may be gone while its children are not.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn group_running(data_dir: &Path, id: &str, group: u32) -> bool {
    std::fs::read_dir("/proc").into_iter().flatten().flatten().any(|entry| {
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse().ok()) else { return false };
        // The command name ends with the last ')'; then state, parent, group.
        std::fs::read_to_string(entry.path().join("stat")).is_ok_and(|stat| stat.rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(2)?.parse().ok()) == Some(group)) && belongs_to(data_dir, id, pid)
    })
}

/// The environment of a plugin process names its data directory, so a reused
/// process number is not taken for it.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn belongs_to(data_dir: &Path, id: &str, pid: u32) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(environment) = std::fs::read(format!("/proc/{pid}/environ")) else { return false };
    let mut expected = b"SHENKO_PLUGIN_DATA=".to_vec();
    expected.extend_from_slice(plugin_data_dir(data_dir, id).as_os_str().as_bytes());
    environment.split(|byte| *byte == 0).any(|entry| entry == expected)
}
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub fn still_running(_data_dir: &Path, _id: &str, status: &ProcessStatus) -> bool {
    status.pid.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(id: &str, version: &str, kind: &str, description: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "schema": MANIFEST_SCHEMA, "id": id, "version": version, "description": "test",
            "run": {"program": "/bin/true"},
            "tools": [{"kind": kind, "version": 1, "mcp_tool": "t", "description": description, "effect": "none",
                "input_schema": {"type": "object", "properties": {"q": {}}, "required": ["q"]},
                "command": {"name": kind.replace('.', "-"), "positional": ["q"]}}],
            "provides": {"browser_engine": true},
        })).unwrap()
    }

    fn archive(root: &Path, name: &str, extra: impl FnOnce(&mut tar::Builder<flate2::write::GzEncoder<std::fs::File>>)) -> PathBuf {
        let path = root.join(format!("{name}.tar.gz"));
        let file = std::fs::File::create(&path).unwrap();
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(file, flate2::Compression::fast()));
        let bytes = manifest("fixture", "1", "fixture.read", "Input {\"q\":\"...\"}");
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        builder.append_data(&mut header, "top/plugin.json", bytes.as_slice()).unwrap();
        extra(&mut builder);
        builder.into_inner().unwrap().finish().unwrap();
        path
    }

    #[test]
    fn an_archive_cannot_write_outside_its_package() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(&root.path().join("node")).unwrap();
        let entry = |kind: tar::EntryType, path: &'static str, link: Option<&'static str>| {
            move |builder: &mut tar::Builder<_>| {
                let mut header = tar::Header::new_gnu();
                // Written directly: the builder itself refuses such names.
                header.as_old_mut().name[..path.len()].copy_from_slice(path.as_bytes());
                if let Some(link) = link { header.set_link_name(link).unwrap(); }
                header.set_entry_type(kind);
                header.set_mode(0o644);
                header.set_size(0);
                header.set_cksum();
                builder.append(&header, std::io::empty()).unwrap();
            }
        };
        use tar::EntryType::{Fifo, Link, Regular, Symlink};
        let bad = [
            archive(root.path(), "parent", entry(Regular, "top/../../escaped", None)),
            archive(root.path(), "absolute", entry(Regular, "/tmp/shenko-escaped", None)),
            archive(root.path(), "symlink", entry(Symlink, "top/link", Some("/etc"))),
            archive(root.path(), "hardlink", entry(Link, "top/link", Some("/etc/hostname"))),
            archive(root.path(), "fifo", entry(Fifo, "top/pipe", None)),
            archive(root.path(), "twice", entry(Regular, "top/plugin.json", None)),
        ];
        for (path, reason) in bad.iter().zip(["leaves", "leaves", "link or a special", "link or a special", "link or a special", "write package file"]) {
            let error = format!("{:#}", install(&mut node, root.path(), path, true).unwrap_err());
            assert!(error.contains(reason), "{}: {error}", path.display());
        }
        assert!(installed_packages(&node).unwrap().0.is_empty());
        assert_eq!(std::fs::read_dir(root.path().join("plugins")).unwrap().count(), 1, "a refused archive left more than the lock file");
        // What a killed install leaves behind.
        let stale = [root.path().join("plugins/.staging-x/file"), root.path().join("plugins/fixture").join("0".repeat(64)).join("file")];
        for file in &stale { std::fs::create_dir_all(file).unwrap(); }
        let installed = install(&mut node, root.path(), &archive(root.path(), "good", |_| {}), true).unwrap();
        assert!(installed.verify(root.path()).unwrap().join("plugin.json").is_file());
        assert!(stale.iter().all(|file| !file.exists()), "files of an interrupted install stayed");
        assert_eq!(browser_engine_files(&node, root.path()).unwrap()[0].path, root.path().join("plugins/fixture/data/browser-engine.json"));
    }

    #[test]
    fn the_packages_of_this_repository_install_beside_each_other() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(&root.path().join("node")).unwrap();
        let sources = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugins")).unwrap();
        for source in sources.map(|entry| entry.unwrap().path()).filter(|path| path.join("plugin.json").is_file()) {
            install(&mut node, root.path(), &source, true).unwrap();
        }
        assert!(installed_packages(&node).unwrap().0.len() >= 3);
    }

    #[test]
    fn a_published_tool_and_its_names_stay_what_they_were() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(&root.path().join("node")).unwrap();
        let mut put = |id: &str, version: &str, kind: &str, description: &str| {
            let source = root.path().join("source");
            std::fs::create_dir_all(&source).unwrap();
            std::fs::write(source.join("plugin.json"), manifest(id, version, kind, description)).unwrap();
            install(&mut node, root.path(), &source, false).map(|_| ()).map_err(|error| format!("{error:#}"))
        };
        let shape = "Input {\"q\":\"...\"}";
        put("one", "1", "one.read", shape).unwrap();
        assert!(put("one", "1", "one.read", "Other {\"q\":1}").is_err(), "one version, two contents");
        assert!(put("one", "2", "one.read", "Other {\"q\":1}").unwrap_err().contains("higher version"));
        assert!(put("two", "1", "one.read", shape).unwrap_err().contains("already used"));
        assert!(put("two", "1", "memory.read", shape).unwrap_err().contains("belongs to Shenko"));
        assert!(put("two", "1", "two.read", "no shape").unwrap_err().contains("JSON shape"));
        for version in ["2", "3"] { put("one", version, "one.read", shape).unwrap(); }
        assert_eq!(rollback(&mut node, root.path(), "one").unwrap().package.manifest.version, "2");
        // Its next version drops the tool, another plugin takes the name.
        let source = root.path().join("source");
        let mut put = |id: &str, version: &str, kind: &str| {
            std::fs::write(source.join("plugin.json"), manifest(id, version, kind, shape)).unwrap();
            install(&mut node, root.path(), &source, false).unwrap();
        };
        put("one", "3.1", "one.other");
        put("two", "1", "one.read");
        assert!(format!("{:#}", rollback(&mut node, root.path(), "one").unwrap_err()).contains("already used by plugin two"));
        remove(&mut node, root.path(), "two").unwrap();
        remove(&mut node, root.path(), "one").unwrap();
        assert!(installed_package(&node, "one").is_err());
        // A child may still hold the removed tool.
        std::fs::write(source.join("plugin.json"), manifest("one", "4", "one.read", "Other {\"q\":1}")).unwrap();
        assert!(install(&mut node, root.path(), &source, false).is_err());
        std::fs::write(source.join("plugin.json"), manifest("one", "3", "one.read", shape)).unwrap();
        install(&mut node, root.path(), &source, true).unwrap();
        assert!(installed_package(&node, "one").unwrap().enabled);
    }

    #[test]
    fn a_cognition_only_plugin_installs_without_run_or_tools() {
        let root = tempfile::tempdir().unwrap();
        let mut node = Node::open(&root.path().join("node")).unwrap();
        let source = root.path().join("cognition-pack");
        std::fs::create_dir_all(source.join("cognition")).unwrap();
        std::fs::write(source.join("cognition/unit.md"), "---\nid: awareness.sample\nversion: 0.1.0\n---\n\nReflective note.\n").unwrap();
        std::fs::write(source.join("plugin.json"), serde_json::to_vec(&json!({
            "schema": MANIFEST_SCHEMA,
            "id": "cognition-pack",
            "version": "0.1.0",
            "description": "cognition-only pack",
            "provides": {"cognition": ["cognition/unit.md"]},
        })).unwrap()).unwrap();
        let installed = install(&mut node, root.path(), &source, true).unwrap();
        assert!(!installed.package.manifest.has_process());
        assert!(installed.enabled);
        assert_eq!(installed.package.manifest.provides.cognition, vec!["cognition/unit.md"]);
        // Empty plugin (no tools, no browser_engine, no cognition) is still refused.
        let empty = root.path().join("empty-pack");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::write(empty.join("plugin.json"), serde_json::to_vec(&json!({
            "schema": MANIFEST_SCHEMA,
            "id": "empty-pack",
            "version": "0.1.0",
            "description": "empty",
        })).unwrap()).unwrap();
        assert!(install(&mut node, root.path(), &empty, true).is_err());
        // Tool plugin without `run` is refused.
        let no_run = root.path().join("no-run");
        std::fs::create_dir_all(&no_run).unwrap();
        std::fs::write(no_run.join("plugin.json"), serde_json::to_vec(&json!({
            "schema": MANIFEST_SCHEMA,
            "id": "no-run",
            "version": "0.1.0",
            "description": "missing run",
            "tools": [{"kind": "demo.read", "version": 1, "mcp_tool": "t", "description": "Input {\"q\":\"...\"}", "effect": "none",
                "input_schema": {"type": "object", "properties": {"q": {}}, "required": ["q"]}}],
        })).unwrap()).unwrap();
        assert!(format!("{:#}", install(&mut node, root.path(), &no_run, true).unwrap_err()).contains("must declare run"));
    }
}
