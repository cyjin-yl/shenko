//! SelfKnowledgeProvider
//! Built-in, replaceable self-explanation plugin.
//! Provides self:// resources: runtime, docs, source, design.
//! Binds running artifact → source revision → docs → design philosophy.
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tracing::{info, debug};
use shenko_types::capabilities::ChannelCapabilities;
use shenko_types::ids::EntityId;
use shenko_types::object::{Digest, VersionedRef};
use shenko_types::agent::AgentCapability;
use chrono::{DateTime, Utc};
use std::collections::HashSet;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};

/// Maximum number of files the source index covers.
const MAX_INDEXED_FILES: usize = 160;
/// Maximum bytes of one indexed file.
const MAX_INDEXED_FILE_BYTES: usize = 64 * 1024;

/// Resource entry types — self://
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelfResourceKind {
    Runtime,   // self://runtime — active generation, plugins, hooks, provider capabilities
    Docs,      // self://docs — user manual, plugin dev guide, command help
    Source,    // self://source — actual source code, public interfaces, build recipes
    Design,    // self://design — SPEC, design philosophy, architecture decisions
}

impl SelfResourceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SelfResourceKind::Runtime => "runtime",
            SelfResourceKind::Docs => "docs",
            SelfResourceKind::Source => "source",
            SelfResourceKind::Design => "design",
        }
    }

    /// Parse the serialized kind name; unknown kinds are rejected so a misspelt
    /// filter is an explicit failure, not a silently empty list.
    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim() {
            "runtime" => Some(SelfResourceKind::Runtime),
            "docs" => Some(SelfResourceKind::Docs),
            "source" => Some(SelfResourceKind::Source),
            "design" => Some(SelfResourceKind::Design),
            _ => None,
        }
    }
}

/// A self-knowledge resource record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfResource {
    pub resource_id: EntityId,
    pub kind: SelfResourceKind,
    pub uri: String,             // e.g. "self://runtime/plugins"
    pub title: String,
    pub content: String,
    pub source_revision: Option<String>,  // git SHA of source this was built from
    pub artifact_digest: Option<String>,  // digest of the running artifact
    pub doc_revision: Option<String>,     // documentation version
    pub applicable_version: Option<String>,
    pub cached_at: DateTime<Utc>,
    pub status: ResourceStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceStatus {
    Current,       // verified against running generation
    Stale,         // needs reindex
    Candidate,     // from a candidate build, not yet active
    Unknown,
}

impl ResourceStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ResourceStatus::Current => "current",
            ResourceStatus::Stale => "stale",
            ResourceStatus::Candidate => "candidate",
            ResourceStatus::Unknown => "unknown",
        }
    }
}

/// The fact status of one self-knowledge answer item.
///
/// Installation, enablement and observation are separate facts. A registered
/// capability is not reported as observed until the runtime has probed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelfItemStatus {
    Planned,
    Candidate,
    Installed,
    Enabled,
    Observed,
    Unknown,
}

impl SelfItemStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            SelfItemStatus::Planned => "planned",
            SelfItemStatus::Candidate => "candidate",
            SelfItemStatus::Installed => "installed",
            SelfItemStatus::Enabled => "enabled",
            SelfItemStatus::Observed => "observed",
            SelfItemStatus::Unknown => "unknown",
        }
    }
}

/// The exact generation and content identities one self-knowledge answer used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfAnchor {
    pub generation: String,
    pub artifact_digest: Option<String>,
    pub source_digest: Option<String>,
    pub plugin_lock_digest: Option<String>,
    pub docs_digest: Option<String>,
    pub state_revision: String,
}

/// A target whose facts a self-knowledge answer may use.
#[derive(schemars::JsonSchema, Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SelfTarget {
    #[default]
    Active,
    Generation { id: String },
    Candidate { id: String },
    Source { revision: String },
}

/// One honest gap in a self-knowledge answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfMissing {
    pub kind: String,
    pub reason: String,
}

/// The installed contract facts of one native capability.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfContractRecord {
    pub capability_id: String,
    pub contract_digest: String,
    pub contract: String,
    pub implementation: VersionedRef,
    pub documentation: Vec<String>,
    pub recovery: Vec<String>,
    pub conformance_cases: Vec<String>,
}

/// One resolved target and the exact resources it admits.
#[derive(Debug, Clone)]
pub struct SelfTargetResolution {
    pub anchor: SelfAnchor,
    pub resources: Vec<SelfResource>,
    pub missing: Vec<SelfMissing>,
}

/// SelfKnowledgeProvider — answers "how do I work, why this way, is X enabled"
pub struct SelfKnowledgeProvider {
    resources: RwLock<Vec<SelfResource>>,
    build_manifest: RwLock<BuildManifest>,
    state_revision: AtomicU64,
    generation_revision: AtomicU64,
    contracts: RwLock<Vec<SelfContractRecord>>,
    /// The native finite-child definitions this instance actually registered.
    /// The definitions the subject calls, then those only a child can use.
    native_definitions: RwLock<(Vec<(String, u32)>, Vec<(String, u32)>)>,
    /// The cognition units this instance actually installed.
    cognition_units: RwLock<Vec<crate::cognition::CognitionUnit>>,
    /// The live agent-visible capability catalog of the runtime registry.
    agent_capabilities: RwLock<Vec<AgentCapability>>,
    /// What every installed channel can really do, as its plugin declared it.
    channel_capabilities: RwLock<Vec<(String, String, ChannelCapabilities)>>,
}

/// Build manifest — binds running artifact to source/docs/design
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildManifest {
    pub manifest_id: EntityId,
    pub generation: String,           // RuntimeGeneration
    pub source_revision: String,      // git SHA
    pub artifact_digest: String,      // build artifact digest
    pub spec_version: String,         // version of the domain contracts
    pub plugin_lock: Vec<PluginLockEntry>,
    pub data_schema_version: u32,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginLockEntry {
    pub plugin_id: EntityId,
    pub name: String,
    pub version: String,
    pub digest: String,
}

impl SelfKnowledgeProvider {
    pub fn new(source_revision: &str, spec_version: &str) -> Self {
        let manifest = BuildManifest {
            manifest_id: EntityId::new(),
            generation: "seed".to_string(),
            source_revision: source_revision.to_string(),
            artifact_digest: String::new(),
            spec_version: spec_version.to_string(),
            plugin_lock: vec![],
            data_schema_version: 1,
            created_at: Utc::now(),
        };

        let provider = Self {
            resources: RwLock::new(vec![]),
            build_manifest: RwLock::new(manifest),
            state_revision: AtomicU64::new(1),
            generation_revision: AtomicU64::new(1),
            contracts: RwLock::new(vec![]),
            native_definitions: RwLock::default(),
            cognition_units: RwLock::new(vec![]),
            agent_capabilities: RwLock::new(vec![]),
            channel_capabilities: RwLock::new(vec![]),
        };
        provider.seed_default_resources();
        provider
    }

    /// Seed default self-knowledge resources.
    fn seed_default_resources(&self) {
        let now = Utc::now();
        let revision = self.build_manifest.read().source_revision.clone();

        let defaults = vec![
            SelfResource {
                resource_id: EntityId::new(),
                kind: SelfResourceKind::Design,
                uri: "self://design/philosophy".into(),
                title: "设计哲学".into(),
                content: "Shenko 是面向 personal agent 的最小框架。编码、聊天、研究、远程控制和电子产品可组合。\
                         永续主体是一条真正持续的 thought loop，不因任务为空而停止。\
                         一切插件化，核心不编入业务逻辑。".into(),
                source_revision: Some(revision.clone()),
                artifact_digest: None,
                doc_revision: Some("0.6.2".into()),
                applicable_version: Some("0.6.2".into()),
                cached_at: now,
                status: ResourceStatus::Current,
            },
            SelfResource {
                resource_id: EntityId::new(),
                kind: SelfResourceKind::Docs,
                uri: "self://docs/plugin-dev".into(),
                title: "插件开发指南".into(),
                content: "插件通过 cordis-rs backbone 注册。实现 Plugin trait (meta/start/stop)。\
                         提供 capability 声明。effect 合同按 docs/specs/durable-state.md#spec-36 声明：\
                         reset/restore/replay/cancel/compensate 五种区分。".into(),
                source_revision: Some(revision.clone()),
                artifact_digest: None,
                doc_revision: Some("0.6.2".into()),
                applicable_version: Some("0.6.2".into()),
                cached_at: now,
                status: ResourceStatus::Current,
            },
            SelfResource {
                resource_id: EntityId::new(),
                kind: SelfResourceKind::Source,
                uri: "self://source/layout".into(),
                title: "源码结构".into(),
                content: "crates/shenko-types (协议类型), shenko-store (SQLite+CAS), \
                         shenko-kernel (插件注册+生命周期), shenko-broker (推理调度), \
                         shenko-subject (持续主体), shenko-memory, shenko-channel-napcat, \
                         shenko-exec-host (有限 native child：host.printf/history.query/self.knowledge.query), \
                         shenko-exec-ssh (SSH+tmux seat), shenko-wasm, \
                         shenko-repl (WASI REPL sessions + R0 journal), \
                         shenko-compact-budget, shenko-compact-snap, \
                         shenko-awareness-core (觉察单元+自解释), shenko-node (安装单元/节点), \
                         shenko-quota, shenko-context-policy, shenko-ui, shenko-seed".into(),
                source_revision: Some(revision),
                artifact_digest: None,
                doc_revision: None,
                applicable_version: None,
                cached_at: now,
                status: ResourceStatus::Current,
            },
        ];

        let count = defaults.len();
        self.resources.write().extend(defaults);
        info!("self-knowledge provider seeded with {} resources", count);
    }

    /// Query self-knowledge by URI or keyword.
    pub fn query(&self, query: &str) -> Vec<SelfResource> {
        let resources = self.resources.read();
        let q = query.to_lowercase();
        resources.iter().filter(|r| {
            r.uri.to_lowercase().contains(&q)
                || r.title.to_lowercase().contains(&q)
                || r.content.to_lowercase().contains(&q)
        }).cloned().collect()
    }

    /// Get resource by URI
    pub fn get(&self, uri: &str) -> Option<SelfResource> {
        self.resources.read().iter().find(|r| r.uri == uri).cloned()
    }

    /// List all resources of a kind
    pub fn list(&self, kind: SelfResourceKind) -> Vec<SelfResource> {
        self.resources.read().iter().filter(|r| r.kind == kind).cloned().collect()
    }

    /// Install or update a resource.
    pub fn install_resource(&self, resource: SelfResource) {
        let mut resources = self.resources.write();
        // Replace if same URI exists
        if let Some(existing) = resources.iter_mut().find(|r| r.uri == resource.uri) {
            *existing = resource;
        } else {
            resources.push(resource);
        }
        self.bump_state();
    }

    fn bump_state(&self) {
        self.state_revision.fetch_add(1, Ordering::SeqCst);
    }

    /// The monotonic revision of this provider's installed facts.
    pub fn state_revision(&self) -> u64 {
        self.state_revision.load(Ordering::SeqCst)
    }

    /// The monotonic revision of active-generation changes.
    pub fn generation_revision(&self) -> u64 {
        self.generation_revision.load(Ordering::SeqCst)
    }

    /// Record what this instance actually installed, R124.
    ///
    /// `self://runtime/capabilities` is built from the real registries, not from
    /// a template: `direct` are the registered `(kind, version)` pairs the
    /// subject calls itself, `child_only` those it can only grant to a finite
    /// child, and `cognition_units` the installed cognition units with version
    /// and state. The live agent-visible
    /// capability catalog is added separately by
    /// [`SelfKnowledgeProvider::install_agent_capabilities`]; all three
    /// sections are rendered into the same resource. A capability absent
    /// from this snapshot is absent from the running instance; the caller must
    /// not blend registry facts with a static product feature list.
    pub fn install_runtime_capabilities(
        &self,
        direct: &[(String, u32)],
        child_only: &[(String, u32)],
        cognition_units: &[crate::cognition::CognitionUnit],
    ) {
        *self.native_definitions.write() = (direct.to_vec(), child_only.to_vec());
        *self.cognition_units.write() = cognition_units.to_vec();
        self.render_runtime_capabilities();
    }

    /// Record the live agent-visible capability catalog.
    ///
    /// This is the runtime registry's own snapshot of what this agent can
    /// actually use right now: the capability ids it advertises, their
    /// versions, what they do and whether they are enabled. It is kept
    /// separate from the native-definition and cognition-unit sections so a
    /// later registry refresh does not have to re-read the other two.
    pub fn install_agent_capabilities(&self, capabilities: &[AgentCapability]) {
        *self.agent_capabilities.write() = capabilities.to_vec();
        self.render_runtime_capabilities();
    }

    /// Refresh the installed-unit section after a runtime change.
    ///
    /// Installing, enabling or judging a unit changes what this instance
    /// offers. The self-knowledge view is rebuilt from the installation
    /// authority again, so the answer about "is it enabled" is the live fact
    /// and not the snapshot from startup.
    pub fn refresh_cognition_units(&self, cognition_units: &[crate::cognition::CognitionUnit]) {
        *self.cognition_units.write() = cognition_units.to_vec();
        self.render_runtime_capabilities();
    }

    /// Record what every installed channel can really do.
    ///
    /// This is the same kind of registry snapshot as the sections above: the
    /// table each installed plugin declared, with the account it serves. A
    /// channel absent from this list is not installed, and a field that is
    /// `false` is a promise the platform does not keep — so the subject can
    /// read what it may actually attempt before it promises something.
    pub fn install_channel_capabilities(
        &self,
        capabilities: &[(String, String, ChannelCapabilities)],
    ) {
        *self.channel_capabilities.write() = capabilities.to_vec();
        self.render_runtime_capabilities();
    }

    /// Rebuild `self://runtime/capabilities` from the recorded registries.
    ///
    /// Every section is a registry snapshot of this instance, never a static
    /// product feature list: a capability absent from this text is absent
    /// from the running instance.
    fn render_runtime_capabilities(&self) {
        let (direct, child_only) = self.native_definitions.read().clone();
        let cognition_units = self.cognition_units.read().clone();
        let agent_capabilities = self.agent_capabilities.read().clone();
        let channel_capabilities = self.channel_capabilities.read().clone();
        let mut content = String::from(
            "本实例当前实际注册的能力（注册表快照，安装变化后更新；不是产品全量功能清单，\
            未列出的能力不存在于当前实例）。\n\n\
            你能直接调用的 native 任务（格式 kind:version；调用工具表中的同名工具）：",
        );
        let list = |content: &mut String, definitions: Vec<(String, u32)>| {
            if definitions.is_empty() {
                content.push_str("\n- （无）");
            }
            for (kind, version) in definitions {
                content.push_str(&format!("\n- {kind}:{version}"));
            }
        };
        list(&mut content, direct);
        content.push_str(
            "\n\n只有 child 能用的 native 任务（格式 kind:version；你直接调用会被拒绝。\
            委派 model.child，在 tools 中写 {\"kind\":\"…\",\"definition_version\":版本}，\
            child 再用 [tool:kind:version] {json} 调用）：",
        );
        list(&mut content, child_only);
        content.push_str("\n\n已安装的认知单元（安装权威：Node 安装单元）：");
        if cognition_units.is_empty() {
            content.push_str("\n- （无）");
        }
        for unit in cognition_units {
            let state = unit.state.as_str();
            content.push_str(&format!(
                "\n- {}@{}（{state}）— {}",
                unit.unit_id, unit.revision, unit.capability_card
            ));
        }
        content.push_str("\n\n实时 agent 能力目录（运行时注册表快照；不是产品全量功能清单）：");
        if agent_capabilities.is_empty() {
            content.push_str("\n- （无）");
        }
        for capability in &agent_capabilities {
            let state = if capability.enabled { "可发现" } else { "不可发现" };
            let verified = match &capability.model_verification {
                shenko_types::plugin_runtime::ModelVerification::Unverified => "未做模型可用性验证".to_string(),
                shenko_types::plugin_runtime::ModelVerification::Verified { evidence_ref, rubric_version } =>
                    format!("模型可用性验证 rubric={rubric_version} evidence={}:{}", evidence_ref.locator, evidence_ref.digest),
            };
            content.push_str(&format!(
                "\n- {}@{}（{state}；health={}；{verified}）— {}",
                capability.capability_id, capability.version, capability.health.as_str(), capability.description
            ));
        }
        content.push_str("\n\n已安装通道的真实能力（插件自己的声明；false 表示不承诺该动作，不是平台也许接受）：");
        if channel_capabilities.is_empty() {
            content.push_str("\n- （无）");
        }
        for (channel, account, capabilities) in &channel_capabilities {
            let mut offered: Vec<&str> = Vec::new();
            if capabilities.direct {
                offered.push("单聊");
            }
            if capabilities.group {
                offered.push("群聊");
            }
            if capabilities.thread {
                offered.push("话题");
            }
            if capabilities.guild_channel {
                offered.push("频道");
            }
            if capabilities.rich_text {
                offered.push("富文本");
            }
            if capabilities.attachments {
                offered.push("附件");
            }
            if capabilities.edit {
                offered.push("编辑");
            }
            if capabilities.retract {
                offered.push("撤回");
            }
            if capabilities.typing {
                offered.push("正在输入");
            }
            if capabilities.proactive {
                offered.push("主动投递");
            }
            content.push_str(&format!(
                "\n- {channel}（{account}）：{}",
                if offered.is_empty() {
                    "无可承诺的动作".to_string()
                } else {
                    offered.join("、")
                }
            ));
            for note in &capabilities.notes {
                content.push_str(&format!("\n    - {note}"));
            }
        }
        let revision = self.build_manifest.read().source_revision.clone();
        // An unchanged registry keeps the resource a reader already cited.
        if self.resources.read().iter().any(|resource| resource.uri == "self://runtime/capabilities"
            && resource.status == ResourceStatus::Current && resource.content == content
            && resource.source_revision.as_ref() == Some(&revision))
        {
            return;
        }
        self.install_resource(SelfResource {
            resource_id: EntityId::new(),
            kind: SelfResourceKind::Runtime,
            uri: "self://runtime/capabilities".into(),
            title: "当前实例已安装能力清单".into(),
            content,
            source_revision: Some(revision),
            artifact_digest: None,
            doc_revision: None,
            applicable_version: None,
            cached_at: Utc::now(),
            status: ResourceStatus::Current,
        });
    }

    /// Invalidate cached resources when generation changes.
    pub fn invalidate_on_generation_change(&self, new_generation: &str) {
        let mut resources = self.resources.write();
        for r in resources.iter_mut() {
            if r.status == ResourceStatus::Current {
                r.status = ResourceStatus::Stale;
            }
        }
        let mut manifest = self.build_manifest.write();
        manifest.generation = new_generation.to_string();
        self.generation_revision.fetch_add(1, Ordering::SeqCst);
        self.bump_state();
        debug!("self-knowledge invalidated for generation {}", new_generation);
    }

    /// Publish the build manifest as a readable runtime resource.
    ///
    /// The manifest binds the running artifact to its source revision, its
    /// plugin lock and its data schema. It is a runtime fact, so it is
    /// published with the generation it belongs to and invalidated with it.
    pub fn install_manifest_resource(&self) {
        let manifest = self.manifest();
        let content = serde_json::to_string_pretty(&manifest).unwrap_or_default();
        self.install_resource(SelfResource {
            resource_id: EntityId::new(),
            kind: SelfResourceKind::Runtime,
            uri: "self://runtime/manifest".into(),
            title: "Running build manifest".into(),
            content,
            source_revision: Some(manifest.source_revision.clone()),
            artifact_digest: Some(manifest.artifact_digest.clone()),
            doc_revision: None,
            applicable_version: Some(manifest.spec_version.clone()),
            cached_at: Utc::now(),
            status: ResourceStatus::Current,
        });
    }

    /// Index the actual files of the running artifact.
    ///
    /// The index is built from the files that exist on this node, not from a
    /// description of them. Every entry keeps the path it came from, the
    /// revision it was read at and the digest of its bytes, so an answer can
    /// be traced back to a real file. When the source tree is not present the
    /// index says exactly that instead of describing a repository that is
    /// not here.
    pub fn install_source_index(&self, root: &Path, revision: &str) -> anyhow::Result<usize> {
        // Resolve the current documentation before replacing the old index.
        // An unreadable or invalid inventory is not evidence that the old root
        // documents still describe the running tree.
        let mut entries = if root.is_dir() {
            collect_current_documents(root)?
        } else {
            Vec::new()
        };
        let mut resources = self.resources.write();
        // A re-index replaces the previous file resources instead of keeping
        // a second copy of the same tree.
        resources.retain(|resource| {
            resource.uri != "self://source/layout"
                && !resource.uri.starts_with("self://source/files/")
                && !resource.uri.starts_with("self://docs/files/")
                && !resource.uri.starts_with("self://design/files/")
        });
        if !root.is_dir() {
            resources.push(SelfResource {
                resource_id: EntityId::new(),
                kind: SelfResourceKind::Source,
                uri: "self://source/layout".into(),
                title: "Source tree location".into(),
                content: format!("This running instance has no source tree at {}. A feature that exists in the repository main branch is not a capability of this instance.", root.display()),
                source_revision: Some(revision.to_string()),
                artifact_digest: None,
                doc_revision: None,
                applicable_version: None,
                cached_at: Utc::now(),
                status: ResourceStatus::Unknown,
            });
            self.bump_state();
            return Ok(0);
        }
        collect_indexed(root, &root.join("docs"), &mut entries);
        collect_indexed(root, &root.join(".agents").join("skills"), &mut entries);
        collect_crate_entries(root, &mut entries);
        let mut indexed = 0usize;
        let mut seen = HashSet::new();
        for (relative, kind, absolute) in entries {
            if !seen.insert(relative.clone()) {
                continue;
            }
            if indexed >= MAX_INDEXED_FILES {
                break;
            }
            let Ok(bytes) = std::fs::read(&absolute) else {
                continue;
            };
            let truncated = bytes.len() > MAX_INDEXED_FILE_BYTES;
            let slice = if truncated { &bytes[..MAX_INDEXED_FILE_BYTES] } else { &bytes[..] };
            let digest = shenko_types::object::Digest::blake3(slice);
            let mut content = String::from_utf8_lossy(slice).into_owned();
            if truncated {
                content.push_str("\n(this file is longer than the index bound; the full content lives in the source tree)");
            }
            let section = match kind {
                SelfResourceKind::Docs => "docs",
                SelfResourceKind::Design => "design",
                _ => "source",
            };
            resources.push(SelfResource {
                resource_id: EntityId::new(),
                kind,
                uri: format!("self://{section}/files/{relative}"),
                title: relative.clone(),
                content,
                source_revision: Some(revision.to_string()),
                artifact_digest: Some(digest.0),
                doc_revision: None,
                applicable_version: None,
                cached_at: Utc::now(),
                status: ResourceStatus::Current,
            });
            indexed += 1;
        }
        resources.push(SelfResource {
            resource_id: EntityId::new(),
            kind: SelfResourceKind::Source,
            uri: "self://source/layout".into(),
            title: "Files this instance can read".into(),
            content: format!("This instance indexed {indexed} real files at revision {revision}. Every self://source/files/... resource carries its own content digest."),
            source_revision: Some(revision.to_string()),
            artifact_digest: None,
            doc_revision: None,
            applicable_version: None,
            cached_at: Utc::now(),
            status: ResourceStatus::Current,
        });
        self.bump_state();
        Ok(indexed)
    }

    /// The exact content identities used by one answer.
    pub fn anchor(&self) -> SelfAnchor {
        loop {
            let revision = self.state_revision();
            let manifest = self.manifest();
            let (docs_digest, source_digest) = {
                let resources = self.resources.read();
                let mut docs: Vec<_> = resources
                    .iter()
                    .filter(|resource| matches!(resource.kind, SelfResourceKind::Docs | SelfResourceKind::Design))
                    .map(|resource| (resource.uri.as_str(), resource.content.as_str()))
                    .collect();
                docs.sort();
                let mut sources: Vec<_> = resources
                    .iter()
                    .filter(|resource| resource.kind == SelfResourceKind::Source)
                    .filter_map(|resource| {
                        resource.artifact_digest.as_ref().map(|digest| (resource.uri.as_str(), digest.as_str()))
                    })
                    .collect();
                sources.sort();
                let docs_digest = (!docs.is_empty())
                    .then(|| serde_json::to_vec(&docs).ok().map(|bytes| Digest::blake3(&bytes).0))
                    .flatten();
                let source_digest = (!sources.is_empty())
                    .then(|| serde_json::to_vec(&sources).ok().map(|bytes| Digest::blake3(&bytes).0))
                    .flatten();
                (docs_digest, source_digest)
            };
            if self.state_revision() != revision {
                continue;
            }
            return SelfAnchor {
                generation: manifest.generation,
                artifact_digest: (!manifest.artifact_digest.is_empty()).then_some(manifest.artifact_digest),
                source_digest,
                plugin_lock_digest: serde_json::to_vec(&manifest.plugin_lock)
                    .ok()
                    .map(|bytes| Digest::blake3(&bytes).0),
                docs_digest,
                state_revision: revision.to_string(),
            };
        }
    }

    /// Resolve a target without blending another generation's facts into it.
    pub fn resolve_target(&self, target: &SelfTarget) -> SelfTargetResolution {
        loop {
            let before = self.state_revision();
            let anchor = self.anchor();
            let resources = self.resources.read().clone();
            if self.state_revision() != before {
                continue;
            }
            return match target {
            SelfTarget::Active => SelfTargetResolution { anchor, resources, missing: vec![] },
            SelfTarget::Generation { id } if id == &anchor.generation => {
                SelfTargetResolution { anchor, resources, missing: vec![] }
            }
            SelfTarget::Generation { id } => {
                let mut target_anchor = anchor;
                target_anchor.generation = id.clone();
                target_anchor.artifact_digest = None;
                target_anchor.source_digest = None;
                target_anchor.plugin_lock_digest = None;
                target_anchor.docs_digest = None;
                SelfTargetResolution {
                    anchor: target_anchor,
                    resources: vec![],
                    missing: vec![SelfMissing {
                        kind: "generation".into(),
                        reason: format!("generation '{id}' is not retained by this self-knowledge provider"),
                    }],
                }
            }
            SelfTarget::Candidate { id } => {
                let resources: Vec<_> = resources
                    .into_iter()
                    .filter(|resource| {
                        resource.status == ResourceStatus::Candidate
                            || resource.applicable_version.as_deref() == Some(id.as_str())
                    })
                    .collect();
                let missing = if resources.is_empty() {
                    vec![SelfMissing { kind: "candidate".into(), reason: format!("candidate '{id}' has no installed self-knowledge resources") }]
                } else { vec![] };
                SelfTargetResolution { anchor, resources, missing }
            }
            SelfTarget::Source { revision } => {
                let resources: Vec<_> = resources
                    .into_iter()
                    .filter(|resource| resource.source_revision.as_deref() == Some(revision.as_str()))
                    .collect();
                let missing = if resources.is_empty() {
                    vec![SelfMissing { kind: "source".into(), reason: format!("source revision '{revision}' has no indexed self-knowledge resources") }]
                } else { vec![] };
                SelfTargetResolution { anchor, resources, missing }
            }
            };
        }
    }

    /// The fact status of a resource, without deriving observation from install.
    pub fn resource_status(&self, resource: &SelfResource) -> SelfItemStatus {
        if let Some(capability_id) = resource.uri.strip_prefix("self://runtime/contracts/") {
            return self.capability_status(capability_id);
        }
        match resource.status {
            ResourceStatus::Candidate => SelfItemStatus::Candidate,
            ResourceStatus::Unknown => SelfItemStatus::Unknown,
            ResourceStatus::Current if resource.kind == SelfResourceKind::Runtime => SelfItemStatus::Observed,
            ResourceStatus::Current | ResourceStatus::Stale => SelfItemStatus::Installed,
        }
    }

    /// Installed, enabled and observed are separate capability facts.
    pub fn capability_status(&self, capability_id: &str) -> SelfItemStatus {
        let capabilities = self.agent_capabilities.read();
        if let Some(capability) = capabilities.iter().find(|item| item.capability_id == capability_id) {
            if capability.health != shenko_types::plugin_runtime::ProviderHealth::Installed {
                return SelfItemStatus::Observed;
            }
            return if capability.enabled { SelfItemStatus::Enabled } else { SelfItemStatus::Installed };
        }
        if self.contracts.read().iter().any(|contract| contract.capability_id == capability_id) {
            SelfItemStatus::Installed
        } else {
            SelfItemStatus::Unknown
        }
    }

    /// Install the contract facts derived from the live native registry.
    pub fn install_contracts(&self, contracts: &[SelfContractRecord]) {
        *self.contracts.write() = contracts.to_vec();
        let revision = self.build_manifest.read().source_revision.clone();
        let mut resources = self.resources.write();
        resources.retain(|resource| !resource.uri.starts_with("self://runtime/contracts/"));
        for contract in contracts {
            let content = serde_json::to_string_pretty(contract).unwrap_or_default();
            resources.push(SelfResource {
                resource_id: EntityId::new(),
                kind: SelfResourceKind::Runtime,
                uri: contract.contract.clone(),
                title: format!("{} contract", contract.capability_id),
                content,
                source_revision: Some(revision.clone()),
                artifact_digest: Some(contract.implementation.artifact.digest.0.clone()),
                doc_revision: None,
                applicable_version: None,
                cached_at: Utc::now(),
                status: ResourceStatus::Current,
            });
        }
        self.bump_state();
    }

    /// Read one installed capability contract.
    pub fn contract(&self, capability_id: &str) -> Option<SelfContractRecord> {
        self.contracts.read().iter().find(|contract| contract.capability_id == capability_id).cloned()
    }

    /// Update build manifest
    pub fn update_manifest(&self, manifest: BuildManifest) {
        *self.build_manifest.write() = manifest;
        self.bump_state();
    }

    /// Get current build manifest
    pub fn manifest(&self) -> BuildManifest {
        self.build_manifest.read().clone()
    }
}

/// The current contract inventory identifies live domain documents. Discovery
/// does not depend on the historical migration ledger or its archived sources.
#[derive(Deserialize)]
struct ContractDocuments {
    schema_version: u32,
    documents: Vec<String>,
}

fn historical_document(path: &Path) -> bool {
    path.starts_with("docs/history") || path.starts_with("docs/research/archive")
}

/// Put current contracts before supplementary documents so historical files
/// cannot consume the bounded index before the design material is reached.
fn collect_current_documents(
    root: &Path,
) -> anyhow::Result<Vec<(String, SelfResourceKind, String)>> {
    use anyhow::Context;

    let inventory_path = root.join("docs/contracts.json");
    let bytes = std::fs::read(&inventory_path)
        .with_context(|| format!("cannot read current contract inventory {}", inventory_path.display()))?;
    let inventory: ContractDocuments = serde_json::from_slice(&bytes)
        .context("invalid current contract inventory")?;
    anyhow::ensure!(inventory.schema_version == 1, "unsupported current contract inventory schema");
    anyhow::ensure!(!inventory.documents.is_empty(), "current contract inventory has no document targets");

    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for name in ["AGENTS.md", "README.md", "docs/INDEX.md"] {
        let path = root.join(name);
        if path.is_file() {
            seen.insert(name.to_string());
            entries.push((name.to_string(), SelfResourceKind::Docs, path.to_string_lossy().into_owned()));
        }
    }
    for document in inventory.documents {
        let relative = Path::new(&document);
        anyhow::ensure!(
            relative.starts_with("docs")
                && relative.components().all(|component| matches!(component, Component::Normal(_)))
                && relative.extension().is_some_and(|extension| extension == "md")
                && !historical_document(relative),
            "invalid current contract target: {}", document
        );
        if seen.insert(document.clone()) {
            let path = root.join(relative);
            entries.push((document, SelfResourceKind::Design, path.to_string_lossy().into_owned()));
        }
    }
    Ok(entries)
}

/// Collect supplementary documents, excluding historical material that must
/// not be presented as the current design of the running artifact.
fn collect_indexed(
    root: &Path,
    dir: &Path,
    entries: &mut Vec<(String, SelfResourceKind, String)>,
) {
    if !dir.is_dir() {
        return;
    }
    let mut stack = vec![dir.to_path_buf()];
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    while let Some(current) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in read.filter_map(|entry| entry.ok()) {
            let path = entry.path();
            if path.strip_prefix(root).is_ok_and(historical_document) {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().is_some_and(|extension| extension == "md") {
                files.push(path);
            }
        }
    }
    files.sort();
    for path in files {
        let relative = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().into_owned();
        entries.push((relative, SelfResourceKind::Docs, path.to_string_lossy().into_owned()));
    }
}

/// Collect the crate entry points of the source tree.
fn collect_crate_entries(root: &Path, entries: &mut Vec<(String, SelfResourceKind, String)>) {
    let crates_dir = root.join("crates");
    let Ok(read) = std::fs::read_dir(&crates_dir) else {
        return;
    };
    let mut dirs: Vec<std::path::PathBuf> = read
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        for file in ["lib.rs", "main.rs"] {
            let path = dir.join("src").join(file);
            if path.is_file() {
                let relative = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().into_owned();
                entries.push((relative, SelfResourceKind::Source, path.to_string_lossy().into_owned()));
            }
        }
    }
}

#[cfg(test)]
mod capability_state_tests {
    use super::*;
    use shenko_types::agent::AgentCapability;
    use shenko_types::object::{ArtifactRef, Digest, ObjectRef, SchemaRef, VersionedRef};
    use shenko_types::plugin_runtime::{ModelVerification, ProviderHealth};

    fn evidence() -> ObjectRef {
        let digest = Digest::blake3(b"model-verification-evidence");
        ObjectRef {
            digest: digest.clone(),
            bytes: 1,
            media_type: "application/json".into(),
            store_namespace: "test".into(),
            locator: "evidence:rubric".into(),
            codec: SchemaRef {
                name: "model-verification-v1".into(),
                major: 1,
                digest,
            },
        }
    }

    fn contract(capability_id: &str) -> SelfContractRecord {
        let digest = Digest::blake3(capability_id.as_bytes());
        SelfContractRecord {
            capability_id: capability_id.into(),
            contract_digest: digest.0.clone(),
            contract: format!("self://runtime/contracts/{capability_id}"),
            implementation: VersionedRef {
                artifact: ArtifactRef { digest: digest.clone(), locator: format!("native:{capability_id}") },
                symbol: format!("{capability_id}.execute"),
                schema: SchemaRef { name: format!("{capability_id}-v1"), major: 1, digest },
            },
            documentation: vec![],
            recovery: vec![],
            conformance_cases: vec![],
        }
    }

    #[test]
    fn anchor_changes_with_generation_and_installed_state() {
        let provider = SelfKnowledgeProvider::new("source-revision", "spec-1");
        provider.install_manifest_resource();
        let first = provider.anchor();
        assert_eq!(first.generation, "seed");
        assert!(first.artifact_digest.is_none());
        assert!(first.source_digest.is_none());
        assert!(first.plugin_lock_digest.is_some());
        assert!(first.docs_digest.is_some());

        provider.invalidate_on_generation_change("generation-2");
        let second = provider.anchor();
        assert_eq!(second.generation, "generation-2");
        assert_ne!(first.state_revision, second.state_revision);
        assert!(provider.generation_revision() > 1);

        let mut manifest = provider.manifest();
        manifest.artifact_digest = "artifact-generation-2".into();
        provider.update_manifest(manifest);
        let third = provider.anchor();
        assert_eq!(third.artifact_digest.as_deref(), Some("artifact-generation-2"));
        assert_ne!(second.state_revision, third.state_revision);
    }

    #[test]
    fn capability_status_separates_installed_enabled_and_observed() {
        let provider = SelfKnowledgeProvider::new("source-revision", "spec-1");
        provider.install_contracts(&[contract("test.capability")]);
        assert_eq!(provider.capability_status("test.capability"), SelfItemStatus::Installed);

        let mut capability = AgentCapability {
            capability_id: "test.capability".into(),
            version: "1".into(),
            description: "test capability".into(),
            plugin_ref: None,
            enabled: true,
            health: ProviderHealth::Installed,
            model_verification: ModelVerification::Unverified,
        };
        provider.install_agent_capabilities(&[capability.clone()]);
        assert_eq!(provider.capability_status("test.capability"), SelfItemStatus::Enabled);

        capability.health = ProviderHealth::Healthy;
        provider.install_agent_capabilities(&[capability.clone()]);
        assert_eq!(provider.capability_status("test.capability"), SelfItemStatus::Observed);

        capability.enabled = false;
        capability.health = ProviderHealth::Installed;
        provider.install_agent_capabilities(&[capability]);
        assert_eq!(provider.capability_status("test.capability"), SelfItemStatus::Installed);
        assert_eq!(provider.capability_status("absent.capability"), SelfItemStatus::Unknown);
    }

    #[test]
    fn target_resolution_does_not_blend_unavailable_generations() {
        let provider = SelfKnowledgeProvider::new("source-revision", "spec-1");
        provider.install_resource(SelfResource {
            resource_id: EntityId::new(),
            kind: SelfResourceKind::Design,
            uri: "self://design/candidate".into(),
            title: "candidate".into(),
            content: "candidate".into(),
            source_revision: Some("candidate-revision".into()),
            artifact_digest: None,
            doc_revision: None,
            applicable_version: Some("candidate-1".into()),
            cached_at: Utc::now(),
            status: ResourceStatus::Candidate,
        });
        let candidate = provider.resolve_target(&SelfTarget::Candidate { id: "candidate-1".into() });
        assert_eq!(candidate.resources.len(), 1);
        assert!(candidate.missing.is_empty());
        let source = provider.resolve_target(&SelfTarget::Source { revision: "candidate-revision".into() });
        assert_eq!(source.resources.len(), 1);
        let unavailable = provider.resolve_target(&SelfTarget::Generation { id: "not-retained".into() });
        assert!(unavailable.resources.is_empty());
        assert_eq!(unavailable.missing[0].kind, "generation");
    }

    #[test]
    fn capability_index_separates_health_discovery_and_model_evidence() {
        let provider = SelfKnowledgeProvider::new("test-revision", "test-spec");
        provider.install_agent_capabilities(&[AgentCapability {
            capability_id: "test.capability".into(),
            version: "1".into(),
            description: "test capability".into(),
            plugin_ref: None,
            enabled: true,
            health: ProviderHealth::Healthy,
            model_verification: ModelVerification::Unverified,
        }]);
        let content = provider.get("self://runtime/capabilities").unwrap().content;
        assert!(content.contains("可发现"));
        assert!(content.contains("health=healthy"));
        assert!(content.contains("未做模型可用性验证"));

        provider.install_agent_capabilities(&[AgentCapability {
            capability_id: "test.capability".into(),
            version: "1".into(),
            description: "test capability".into(),
            plugin_ref: None,
            enabled: false,
            health: ProviderHealth::Degraded,
            model_verification: ModelVerification::Verified {
                evidence_ref: evidence(),
                rubric_version: 1,
            },
        }]);
        let content = provider.get("self://runtime/capabilities").unwrap().content;
        assert!(content.contains("不可发现"));
        assert!(content.contains("health=degraded"));
        assert!(content.contains("rubric=1 evidence=evidence:rubric:blake3:"));
    }
}
