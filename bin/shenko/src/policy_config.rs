//! Live configuration over runtime consumers: quota ledger, context policy
//! registry, subject runtime bounds, workspace tool profile, update state, and
//! non-secret channel runtime observations.
//!
//! These adapters expose existing consumers through `config.manage` and the
//! Settings UI panel. Each underlying store/registry remains the authority;
//! saving a configuration is never substituted for consumer readback.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64_STD};
use parking_lot::RwLock;
use serde_json::{Value, json};
use shenko_context_policy::PolicyRegistry;
use shenko_exec_host::workspace_tools::{EditorMode, WorkspaceToolsConfig, implementation_digest};
use shenko_node::{
    Node, UNIT_SCHEMA, UnitDescriptor, UnitExport, UnitKind, UnitPackage, UnitRequest,
};
use shenko_store::{
    Store,
    config::{ConfigAdoption, ConfigChange},
};
use shenko_types::object::{Digest, ObjectRef, SchemaRef};
use shenko_ui::config_service::{
    ConfigApplication, ConfigApplyOutcome, ConfigApplyRefusal, ConfigKeySchema, ConfigNamespace,
    ConfigNamespaceHandler, ConfigSelectOption, MemoryBackingLink, MemoryProviderDescriptor,
    MemoryViewEntryCounts, MemoryViewFacet, MemoryViewItem, MemoryViewProvider, MemoryViewQuery,
    MemoryViewResult, builtin_contract,
};

pub const QUOTA_NAMESPACE: &str = "shenko.quota";
pub const QUOTA_KEY: &str = "policy";
pub const CONTEXT_NAMESPACE: &str = "shenko.context-policy";
pub const PREFERENCE_KEY: &str = "compaction_preference";
pub const SUBJECT_NAMESPACE: &str = "shenko.subject";
pub const MAX_OUTPUT_TOKENS_KEY: &str = "max_output_tokens";
pub const ATTENTION_BUDGET_KEY: &str = "attention_budget";
pub const CONSTITUTION_MODE_KEY: &str = "constitution_mode";
pub const WORKSPACE_NAMESPACE: &str = "shenko.workspace";
pub const WORKSPACE_PROFILE_KEY: &str = "profile";
pub const UPDATE_NAMESPACE: &str = "shenko.update";
pub const UPDATE_STATE_KEY: &str = "activation_state";
pub const CHANNELS_NAMESPACE: &str = "shenko.channels";
pub const CHANNELS_CAPABILITIES_KEY: &str = "installed_capabilities";
#[cfg(feature = "compat-mcp")]
pub const PLUGIN_COGNITION_NAMESPACE: &str = "shenko.plugin-cognition";

const CONTEXT_CONSUMER: &str = "shenko-context-policy.selection";
const SUBJECT_INFERENCE_CONSUMER: &str = "shenko-subject.inference";
const SUBJECT_ATTENTION_CONSUMER: &str = "shenko-subject.attention";
const SUBJECT_CONSTITUTION_CONSUMER: &str = "shenko-subject.constitution";
const WORKSPACE_CONSUMER: &str = "shenko-workspace.startup-profile";

const MIN_OUTPUT_TOKENS: u32 = 256;
const MAX_OUTPUT_TOKENS_CAP: u32 = 1_048_576;
const DEFAULT_MAX_EVENTS_PER_STEP: usize = 64;
const MAX_EVENTS_PER_STEP_CAP: usize = 256;
const DEFAULT_IDLE_WAIT_MS: u64 = 80;
const MIN_IDLE_WAIT_MS: u64 = 1;
const MAX_IDLE_WAIT_MS: u64 = 5_000;

const QUOTA_CONTRACT: &[u8] = b"shenko.quota.policy/v1: complete QuotaPolicy; append immutable policy identity/revision; readback latest durable policy; applies to subsequent admissions and observations";
const CONTEXT_CONTRACT: &[u8] = b"shenko.context-policy.compaction_preference/v1: array of strategy ids; requested order is live; unlisted installed strategies follow; missing strategies remain visible in receipt; restore saved order on restart";
const SUBJECT_CONTRACT: &[u8] = b"shenko.subject/v1: live subject runtime bounds (max_output_tokens null=unlimited, attention_budget within kernel bounds); hot reload; persisted via config_entries";
const WORKSPACE_CONTRACT: &[u8] = b"shenko.workspace.profile/v1: workspace tool installation profile (enabled, editor, root) stored in Node unit record; adopted on next process start";
const UPDATE_CONTRACT: &[u8] = b"shenko.update.activation_state/v1: read-only durable slot and generation activation state from Store";
const CHANNELS_CONTRACT: &[u8] = b"shenko.channels.installed_capabilities/v1: read-only non-secret summary of installed channel runtime facts";
#[cfg(feature = "compat-mcp")]
const PLUGIN_COGNITION_CONTRACT: &[u8] = b"shenko.plugin-cognition/v1: dynamic settings for cognition units provided by installed plugin packs; toggle enable/disable or customize title/card/why/cues/body during bootstrap or runtime; hot reload into Node CognitionCatalog";

fn descriptor(
    namespace: &str,
    keys: Vec<ConfigKeySchema>,
    contract: &[u8],
    application: ConfigApplication,
    category: &str,
    title: &str,
    description: &str,
) -> ConfigNamespace {
    let logical_keys: Vec<String> = keys.iter().map(|k| k.key.clone()).collect();
    let schema_key = logical_keys.first().map(String::as_str).unwrap_or("schema");
    ConfigNamespace {
        namespace: namespace.into(),
        schema_ref: SchemaRef {
            name: format!("{namespace}.{schema_key}/v1"),
            major: 1,
            digest: Digest::blake3(contract),
        },
        owner_plugin: builtin_contract(namespace, contract),
        read_contract_ref: builtin_contract(&format!("{namespace}.read"), contract),
        apply_contract_ref: builtin_contract(&format!("{namespace}.apply"), contract),
        capability_refs: Vec::new(),
        application,
        effect_contract_ref: builtin_contract(&format!("{namespace}.effect"), contract),
        logical_keys,
        description: description.into(),
        category: category.into(),
        title: title.into(),
        keys,
    }
}

/// The same immutable policy ledger read by subject/child quota admission and
/// quota observation. An old policy replay is not a new selection: readback
/// below refuses to claim adoption if a later policy is still selected.
pub struct QuotaNamespace(pub Arc<Store>);

impl ConfigNamespaceHandler for QuotaNamespace {
    fn descriptor(&self) -> ConfigNamespace {
        let key_schema = ConfigKeySchema {
            key: QUOTA_KEY.into(),
            title: "Quota Policy".into(),
            description: "Complete QuotaPolicy object governing model admission, switching hysteresis, overage authorization and observation sources. Provide an unused policy_id/revision to select a new revision.".into(),
            value_schema: json!({
                "type": ["object", "null"],
                "properties": {
                    "policy_id": { "type": "string", "format": "uuid" },
                    "revision": { "type": "integer", "minimum": 1 },
                    "profiles": { "type": "array", "items": { "type": "object" } },
                    "assumptions": { "type": "array", "items": { "type": "object" } },
                    "min_progress_per_hour": { "type": "number", "minimum": 0 },
                    "switching_hysteresis": { "type": "number", "minimum": 0 },
                    "on_unknown": { "type": "string" },
                    "allow_overage": { "type": "boolean" },
                    "spending_authority_ref": { "type": ["string", "null"] },
                    "decision_ttl": { "type": "object" },
                    "observation_sources": { "type": "array", "items": { "type": "object" } },
                    "objective": { "type": "string" }
                }
            }),
            control: "object".into(),
            default_value: Value::Null,
            unit: None,
            options: Vec::new(),
            application: Some(ConfigApplication::HotReload),
            read_only: false,
            subject_writable: true,
        };
        descriptor(
            QUOTA_NAMESPACE,
            vec![key_schema],
            QUOTA_CONTRACT,
            ConfigApplication::HotReload,
            "quota",
            "Quota & Admission",
            "Resource policy for model admission and quota observations. Apply one complete QuotaPolicy with an unused policy identity/revision. The latest ledger policy is read at admission; already armed or dispatched sends keep their frozen accounting. Read this value first, preserve its fields, and change the intended policy inputs. This does not supply provider credentials or invent a quota reading.",
        )
    }

    fn read(&self) -> Result<Value> {
        Ok(serde_json::to_value(self.0.latest_quota_policy()?)?)
    }

    fn consumers(&self) -> Vec<String> {
        // Admission is composed for every subject/model child. Optional
        // account observers also read this ledger, but their installation
        // cannot be inferred merely from a policy being configured.
        vec!["shenko-subject.quota-admission".into()]
    }

    fn apply(&self, change: &ConfigChange, desired: &Value) -> Result<ConfigApplyOutcome> {
        // Reject fields the actual typed reader would discard, including
        // nested ones. Re-serializing cannot detect these reliably: valid
        // default-valued fields intentionally disappear from historical
        // policy bytes. This keeps the policy type as the sole schema.
        let mut ignored = Vec::new();
        let policy: shenko_quota::QuotaPolicy =
            serde_ignored::deserialize(desired, |path| ignored.push(path.to_string()))
                .context("resource policy must be one complete QuotaPolicy")
                .map_err(ConfigApplyRefusal::new)?;
        if !ignored.is_empty() {
            return Err(ConfigApplyRefusal::new(anyhow::anyhow!(
                "resource policy contains unknown fields: {}", ignored.join(", ")
            )).into());
        }
        let policy_receipt = self.0.record_quota_policy(&policy, chrono::Utc::now())?;
        ensure!(
            self.0.latest_quota_policy()?.as_ref() == Some(&policy),
            "this immutable policy revision is historical; append a new revision to select it again"
        );
        let detail = format!(
            "policy {} revision {} is the current quota ledger policy; subsequent admission and observation reads use it; existing armed sends retain their bound accounting",
            policy.policy_id, policy.revision,
        );
        let observation = self.0.seal_config_object(
            &json!({
                "schema_version": 1, "change_id": change.change_id,
                "desired_revision": change.desired_revision,
                "policy_commit": policy_receipt.commit_ref,
                "live_value": policy, "observed_at": chrono::Utc::now(),
            }),
            "config-observation",
        )?;
        Ok(ConfigApplyOutcome {
            adopted: self
                .consumers()
                .into_iter()
                .map(|consumer_id| ConfigAdoption {
                    consumer_id,
                    adopted_revision: change.desired_revision,
                    adopted_at_commit: policy_receipt.commit_ref,
                    detail: detail.clone(),
                })
                .collect(),
            observation_refs: vec![observation],
            detail,
        })
    }
}

/// The registry reads this preference at policy selection, so changing it is
/// a synchronous, observable consumer adoption. Unknown ids are preserved as
/// requested preference, without claiming the corresponding provider exists.
pub struct ContextPreferenceNamespace {
    store: Arc<Store>,
    registry: Arc<PolicyRegistry>,
}

impl ContextPreferenceNamespace {
    pub fn open(store: Arc<Store>, registry: Arc<PolicyRegistry>) -> Result<Self> {
        let adoption = store
            .config_adoptions(CONTEXT_NAMESPACE, PREFERENCE_KEY)?
            .into_iter()
            .find(|adoption| adoption.consumer_id == CONTEXT_CONSUMER);
        if let Some(adoption) = adoption {
            let change = store
                .config_change_at_revision(
                    CONTEXT_NAMESPACE,
                    PREFERENCE_KEY,
                    adoption.adopted_revision,
                )?
                .context("adopted context preference has no durable change record")?;
            let reference = adopted_context_reference(&change, &adoption)?;
            let desired = read_context_value(&store.cas, reference)?;
            registry.apply_preference(parse_preference(&desired)?);
        }
        // No adoption means installation order still owns selection. A saved
        // failed or interrupted intent is visible through ConfigValueView,
        // but cannot become a successful adoption just because we restarted.
        // If a recorded adoption was unreadable, return above before the
        // subject's consumers can start with a silently substituted default.
        Ok(Self { store, registry })
    }
}

fn parse_preference(desired: &Value) -> Result<Vec<String>> {
    let ids: Vec<String> = serde_json::from_value(desired.clone())
        .context("compaction preference must be an array of strategy ids")?;
    ensure!(
        ids.iter().all(|id| !id.trim().is_empty()),
        "a strategy id cannot be empty"
    );
    Ok(ids)
}

fn adopted_context_reference<'a>(
    change: &'a ConfigChange,
    adoption: &ConfigAdoption,
) -> Result<&'a ObjectRef> {
    ensure!(
        change.namespace == CONTEXT_NAMESPACE
            && change.logical_key == PREFERENCE_KEY
            && change.desired_revision == adoption.adopted_revision
            && change.adopted.iter().any(|recorded| {
                recorded.consumer_id == CONTEXT_CONSUMER
                    && recorded.adopted_revision == adoption.adopted_revision
                    && recorded.adopted_at_commit == adoption.adopted_at_commit
            }),
        "context preference adoption does not match its durable change"
    );
    change
        .desired_patch_ref
        .as_ref()
        .context("adopted context preference has no sealed value")
}

fn read_context_value(
    cas: &shenko_store::cas::ContentStore,
    reference: &ObjectRef,
) -> Result<Value> {
    let bytes = cas.read_object(&reference.digest)?;
    ensure!(
        bytes.len() as u64 == reference.bytes && Digest::blake3(&bytes) == reference.digest,
        "context preference does not match its sealed reference"
    );
    Ok(serde_json::from_slice(&bytes)?)
}

/// Offline/CLI inspection reports saved intent and recorded adoption, never
/// inventing a live registry observation or changing the installation.
pub fn inspect_context_preference(data_dir: &std::path::Path, default: &[String]) -> Result<Value> {
    // The installation route names the live slot. After a handoff the root
    // database is the retired generation: reading it would report a
    // preference the selected generation never adopted.
    let db_path = crate::runtime_bootstrap::installation_db_path(data_dir)?;
    let snapshot = Store::inspect_config(&db_path, CONTEXT_NAMESPACE, PREFERENCE_KEY)?;
    let desired_revision = snapshot.entry.as_ref().map(|entry| entry.desired_revision);
    let desired_reference = snapshot
        .entry
        .as_ref()
        .and_then(|entry| entry.desired_value_ref.as_ref());
    let adoption = snapshot
        .adoptions
        .iter()
        .find(|adoption| adoption.consumer_id == CONTEXT_CONSUMER);
    let cas = if desired_reference.is_some() || adoption.is_some() {
        Some(shenko_store::cas::ContentStore::open_existing(
            data_dir.join("cas"),
        )?)
    } else {
        None
    };
    let inspect_value = |reference: &ObjectRef| -> (Option<Value>, Option<String>) {
        let read = || {
            read_context_value(
                cas.as_ref().context("configuration CAS unavailable")?,
                reference,
            )
        };
        match read() {
            Ok(value) => {
                let error = parse_preference(&value)
                    .err()
                    .map(|error| format!("{error:#}"));
                (Some(value), error)
            }
            Err(error) => (None, Some(format!("{error:#}"))),
        }
    };
    let (desired_value, desired_value_error) =
        desired_reference.map(inspect_value).unwrap_or((None, None));
    let (adopted_value, adopted_value_error) = match adoption {
        Some(adoption) => {
            let reference = snapshot
                .adopted_changes
                .iter()
                .find(|change| change.desired_revision == adoption.adopted_revision)
                .context("adopted context preference has no durable change record")
                .and_then(|change| adopted_context_reference(change, adoption));
            match reference {
                Ok(reference) => inspect_value(reference),
                Err(error) => (None, Some(format!("{error:#}"))),
            }
        }
        None => (None, None),
    };
    let (preference, source) = if adoption.is_some() {
        if adopted_value_error.is_none() {
            (adopted_value.clone(), "last recorded adoption")
        } else {
            (None, "last recorded adoption unavailable")
        }
    } else {
        (
            Some(json!(default)),
            "installation order (no recorded adoption)",
        )
    };
    Ok(json!({
        "preference": preference, "preference_source": source,
        "desired_revision": desired_revision,
        "desired_value": desired_value, "desired_value_error": desired_value_error,
        "desired_change_state": snapshot.desired_change.as_ref().map(|change| &change.state),
        "adopted_revision": adoption.map(|adoption| adoption.adopted_revision),
        "adopted_value": adopted_value, "adopted_value_error": adopted_value_error,
        "adoptions": snapshot.adoptions,
        "runtime_observed": false,
    }))
}

impl ConfigNamespaceHandler for ContextPreferenceNamespace {
    fn descriptor(&self) -> ConfigNamespace {
        let options = self
            .registry
            .installed()
            .into_iter()
            .map(|(manifest, _epoch)| ConfigSelectOption {
                value: json!(manifest.id),
                label: manifest.id.clone(),
                description: Some(format!("v{} ({})", manifest.version, manifest.contract)),
            })
            .collect();
        let key_schema = ConfigKeySchema {
            key: PREFERENCE_KEY.into(),
            title: "Compaction Strategy Order".into(),
            description: "Ordered list of context compaction strategy IDs. Unlisted installed strategies follow in installation order. Hot-reloads immediately.".into(),
            value_schema: json!({
                "type": "array",
                "items": { "type": "string", "minLength": 1 }
            }),
            control: "string_list".into(),
            default_value: json!(self.registry.preference()),
            unit: None,
            options,
            application: Some(ConfigApplication::HotReload),
            read_only: false,
            subject_writable: true,
        };
        descriptor(
            CONTEXT_NAMESPACE,
            vec![key_schema],
            CONTEXT_CONTRACT,
            ConfigApplication::HotReload,
            "context",
            "Context Compaction",
            "Context compaction strategy preference. Apply an array of strategy ids; omitted installed strategies follow in installation order. An unknown id stays in the requested order and is reported in the receipt, without making the strategy installed. The live registry adopts the order immediately and restores it on restart.",
        )
    }

    fn read(&self) -> Result<Value> {
        Ok(json!(self.registry.preference()))
    }

    fn consumers(&self) -> Vec<String> {
        vec![CONTEXT_CONSUMER.into()]
    }

    fn apply(&self, change: &ConfigChange, desired: &Value) -> Result<ConfigApplyOutcome> {
        let preference = parse_preference(desired).map_err(ConfigApplyRefusal::new)?;
        let adoption = self.registry.apply_preference(preference);
        let observation = self.store.seal_config_object(
            &json!({
                "schema_version": 1, "change_id": change.change_id,
                "desired_revision": change.desired_revision,
                "live_value": self.registry.preference(), "selection": adoption,
            }),
            "config-observation",
        )?;
        let detail = format!(
            "context selection adopted preference {:?}; effective installed order {:?}; unavailable strategy ids {:?}",
            adoption.requested, adoption.adopted, adoption.unknown
        );
        Ok(ConfigApplyOutcome {
            adopted: vec![ConfigAdoption {
                consumer_id: self.consumers().remove(0),
                adopted_revision: change.desired_revision,
                adopted_at_commit: change.updated_commit,
                detail: detail.clone(),
            }],
            observation_refs: vec![observation],
            detail,
        })
    }
}

/// Live subject runtime settings (`max_output_tokens`, `attention_budget`,
/// `constitution_mode`).
/// `max_output_tokens: null` means unlimited / backend-governed so reasoning
/// models can think freely up to the backend's context window.
pub struct SubjectRuntimeNamespace {
    store: Arc<Store>,
    max_output_tokens: RwLock<Option<u32>>,
    max_output_tokens_error: RwLock<Option<String>>,
    attention_budget: RwLock<(usize, u64)>,
    attention_budget_error: RwLock<Option<String>>,
    constitution_mode: RwLock<shenko_types::cognition::ConstitutionProjectionMode>,
    constitution_mode_error: RwLock<Option<String>>,
}

fn load_adopted_subject_value<T, F>(
    store: &Store,
    logical_key: &str,
    consumer_id: &str,
    default_value: T,
    parse: F,
) -> (T, Option<String>)
where
    F: FnOnce(&Value) -> Result<T>,
{
    let adoption = match store.config_adoptions(SUBJECT_NAMESPACE, logical_key) {
        Ok(adoptions) => adoptions
            .into_iter()
            .find(|adoption| adoption.consumer_id == consumer_id),
        Err(error) => {
            return (default_value, Some(format!("saved adoption unreadable: {error}")));
        }
    };
    let Some(adoption) = adoption else {
        return (default_value, None);
    };
    let change = match store.config_change_at_revision(
        SUBJECT_NAMESPACE,
        logical_key,
        adoption.adopted_revision,
    ) {
        Ok(Some(change)) => change,
        Ok(None) => {
            return (
                default_value,
                Some("adopted subject config has no durable change record".into()),
            );
        }
        Err(error) => {
            return (default_value, Some(format!("saved change unreadable: {error}")));
        }
    };
    let matches_adoption = change.namespace == SUBJECT_NAMESPACE
        && change.logical_key == logical_key
        && change.desired_revision == adoption.adopted_revision
        && change.adopted.iter().any(|recorded| {
            recorded.consumer_id == consumer_id
                && recorded.adopted_revision == adoption.adopted_revision
                && recorded.adopted_at_commit == adoption.adopted_at_commit
        });
    if !matches_adoption {
        return (
            default_value,
            Some("adopted subject config does not match its durable change".into()),
        );
    }
    let Some(reference) = change.desired_patch_ref.as_ref() else {
        return (
            default_value,
            Some("adopted subject config has no sealed value".into()),
        );
    };
    match read_context_value(&store.cas, reference).and_then(|value| parse(&value)) {
        Ok(parsed) => (parsed, None),
        Err(error) => (default_value, Some(format!("{error:#}"))),
    }
}

impl SubjectRuntimeNamespace {
    pub fn open(store: Arc<Store>) -> Self {
        let (max_out, max_out_err) = load_adopted_subject_value(
            &store,
            MAX_OUTPUT_TOKENS_KEY,
            SUBJECT_INFERENCE_CONSUMER,
            None,
            parse_max_output_tokens,
        );
        let default_attention = (DEFAULT_MAX_EVENTS_PER_STEP, DEFAULT_IDLE_WAIT_MS);
        let (attention, attention_err) = load_adopted_subject_value(
            &store,
            ATTENTION_BUDGET_KEY,
            SUBJECT_ATTENTION_CONSUMER,
            default_attention,
            parse_attention_budget,
        );
        let (constitution_mode, constitution_mode_err) = load_adopted_subject_value(
            &store,
            CONSTITUTION_MODE_KEY,
            SUBJECT_CONSTITUTION_CONSUMER,
            shenko_types::cognition::ConstitutionProjectionMode::Auto,
            parse_constitution_mode,
        );
        Self {
            store,
            max_output_tokens: RwLock::new(max_out),
            max_output_tokens_error: RwLock::new(max_out_err),
            attention_budget: RwLock::new(attention),
            attention_budget_error: RwLock::new(attention_err),
            constitution_mode: RwLock::new(constitution_mode),
            constitution_mode_error: RwLock::new(constitution_mode_err),
        }
    }
}

fn parse_constitution_mode(
    desired: &Value,
) -> Result<shenko_types::cognition::ConstitutionProjectionMode> {
    serde_json::from_value(desired.clone())
        .context("constitution_mode must be \"auto\", \"full\", or \"layered\"")
}

fn parse_max_output_tokens(desired: &Value) -> Result<Option<u32>> {
    if desired.is_null() {
        return Ok(None);
    }
    let Some(raw) = desired.as_u64() else {
        bail!("max_output_tokens must be null (unlimited) or an integer in {MIN_OUTPUT_TOKENS}..={MAX_OUTPUT_TOKENS_CAP}");
    };
    let cap = u32::try_from(raw)
        .map_err(|_| anyhow::anyhow!("max_output_tokens exceeds u32 range"))?;
    ensure!(
        (MIN_OUTPUT_TOKENS..=MAX_OUTPUT_TOKENS_CAP).contains(&cap),
        "max_output_tokens must be in {MIN_OUTPUT_TOKENS}..={MAX_OUTPUT_TOKENS_CAP}, received {cap}"
    );
    Ok(Some(cap))
}

fn parse_attention_budget(desired: &Value) -> Result<(usize, u64)> {
    let obj = desired
        .as_object()
        .context("attention_budget must be a JSON object with max_events_per_step and idle_wait_ms")?;
    for key in obj.keys() {
        ensure!(
            matches!(key.as_str(), "max_events_per_step" | "idle_wait_ms"),
            "attention_budget contains unknown field '{key}'"
        );
    }
    let max_events = match obj.get("max_events_per_step") {
        Some(v) => {
            let n = v
                .as_u64()
                .context("max_events_per_step must be an integer")?;
            let n = usize::try_from(n).context("max_events_per_step out of range")?;
            ensure!(
                (1..=MAX_EVENTS_PER_STEP_CAP).contains(&n),
                "max_events_per_step must be 1..={MAX_EVENTS_PER_STEP_CAP}, received {n}"
            );
            n
        }
        None => DEFAULT_MAX_EVENTS_PER_STEP,
    };
    let idle_wait_ms = match obj.get("idle_wait_ms") {
        Some(v) => {
            let ms = v.as_u64().context("idle_wait_ms must be an integer")?;
            ensure!(
                (MIN_IDLE_WAIT_MS..=MAX_IDLE_WAIT_MS).contains(&ms),
                "idle_wait_ms must be {MIN_IDLE_WAIT_MS}..={MAX_IDLE_WAIT_MS}, received {ms}"
            );
            ms
        }
        None => DEFAULT_IDLE_WAIT_MS,
    };
    Ok((max_events, idle_wait_ms))
}

impl ConfigNamespaceHandler for SubjectRuntimeNamespace {
    fn descriptor(&self) -> ConfigNamespace {
        let keys = vec![
            ConfigKeySchema {
                key: MAX_OUTPUT_TOKENS_KEY.into(),
                title: "Max Output Tokens".into(),
                description: format!(
                    "Optional per-step output token cap ({MIN_OUTPUT_TOKENS}..={MAX_OUTPUT_TOKENS_CAP}). Set to null for unlimited / backend-governed output so reasoning models can think freely up to the model window."
                ),
                value_schema: json!({
                    "type": ["integer", "null"],
                    "minimum": MIN_OUTPUT_TOKENS,
                    "maximum": MAX_OUTPUT_TOKENS_CAP,
                    "default": null
                }),
                control: "nullable_number".into(),
                default_value: Value::Null,
                unit: Some("tokens".into()),
                options: Vec::new(),
                application: Some(ConfigApplication::HotReload),
                read_only: false,
                subject_writable: true,
            },
            ConfigKeySchema {
                key: ATTENTION_BUDGET_KEY.into(),
                title: "Attention Budget Defaults".into(),
                description: format!(
                    "Kernel-bounded subject pacing defaults: max_events_per_step (1..={MAX_EVENTS_PER_STEP_CAP}) and idle_wait_ms ({MIN_IDLE_WAIT_MS}..={MAX_IDLE_WAIT_MS} ms; Kernel 2 hard cap 5000 ms)."
                ),
                value_schema: json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "max_events_per_step": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_EVENTS_PER_STEP_CAP,
                            "default": DEFAULT_MAX_EVENTS_PER_STEP
                        },
                        "idle_wait_ms": {
                            "type": "integer",
                            "minimum": MIN_IDLE_WAIT_MS,
                            "maximum": MAX_IDLE_WAIT_MS,
                            "default": DEFAULT_IDLE_WAIT_MS
                        }
                    }
                }),
                control: "object".into(),
                default_value: json!({
                    "max_events_per_step": DEFAULT_MAX_EVENTS_PER_STEP,
                    "idle_wait_ms": DEFAULT_IDLE_WAIT_MS,
                }),
                unit: None,
                options: Vec::new(),
                application: Some(ConfigApplication::HotReload),
                read_only: false,
                subject_writable: true,
            },
            ConfigKeySchema {
                key: CONSTITUTION_MODE_KEY.into(),
                title: "Constitution Projection Mode".into(),
                description: "How installed constitution chapters (`cap.subject-constitution`) project into the static system_prompt prefix above persona_section: `auto` (full when constitution fits within 1/3 of context window, layered on smaller windows), `full` (all enabled chapters), or `layered` (pinned core chapters + full chapter index). Omitted entirely when no constitution unit is enabled.".into(),
                value_schema: json!({
                    "type": "string",
                    "enum": ["auto", "full", "layered"],
                    "default": "auto"
                }),
                control: "select".into(),
                default_value: json!("auto"),
                unit: None,
                options: vec![
                    ConfigSelectOption {
                        value: json!("auto"),
                        label: "Auto (context-aware)".into(),
                        description: Some("Full on >=64k windows, layered on <32k windows".into()),
                    },
                    ConfigSelectOption {
                        value: json!("full"),
                        label: "Full".into(),
                        description: Some("Project all enabled constitution chapters into system_prompt prefix".into()),
                    },
                    ConfigSelectOption {
                        value: json!("layered"),
                        label: "Layered".into(),
                        description: Some("Pin core chapters + full chapter index; read other chapters on demand".into()),
                    },
                ],
                application: Some(ConfigApplication::HotReload),
                read_only: false,
                subject_writable: true,
            },
        ];
        descriptor(
            SUBJECT_NAMESPACE,
            keys,
            SUBJECT_CONTRACT,
            ConfigApplication::HotReload,
            "subject",
            "Subject Runtime",
            "Live runtime preferences for the continuous subject loop: optional max_output_tokens (null = unlimited / backend-governed) and kernel-bounded attention pacing defaults.",
        )
    }

    fn read(&self) -> Result<Value> {
        self.read_key(MAX_OUTPUT_TOKENS_KEY)
    }

    fn read_key(&self, logical_key: &str) -> Result<Value> {
        match logical_key {
            MAX_OUTPUT_TOKENS_KEY => {
                if let Some(error) = self.max_output_tokens_error.read().clone() {
                    bail!("saved {SUBJECT_NAMESPACE}/{MAX_OUTPUT_TOKENS_KEY} is not usable: {error}");
                }
                Ok(json!(*self.max_output_tokens.read()))
            }
            ATTENTION_BUDGET_KEY => {
                if let Some(error) = self.attention_budget_error.read().clone() {
                    bail!("saved {SUBJECT_NAMESPACE}/{ATTENTION_BUDGET_KEY} is not usable: {error}");
                }
                let (max_events, idle_wait_ms) = *self.attention_budget.read();
                Ok(json!({
                    "max_events_per_step": max_events,
                    "idle_wait_ms": idle_wait_ms,
                }))
            }
            CONSTITUTION_MODE_KEY => {
                if let Some(error) = self.constitution_mode_error.read().clone() {
                    bail!("saved {SUBJECT_NAMESPACE}/{CONSTITUTION_MODE_KEY} is not usable: {error}");
                }
                Ok(serde_json::to_value(*self.constitution_mode.read())?)
            }
            other => bail!("unknown subject runtime key '{other}'"),
        }
    }

    fn consumers(&self) -> Vec<String> {
        vec![
            SUBJECT_INFERENCE_CONSUMER.into(),
            SUBJECT_ATTENTION_CONSUMER.into(),
            SUBJECT_CONSTITUTION_CONSUMER.into(),
        ]
    }

    fn consumers_for_key(&self, logical_key: &str) -> Vec<String> {
        match logical_key {
            MAX_OUTPUT_TOKENS_KEY => vec![SUBJECT_INFERENCE_CONSUMER.into()],
            ATTENTION_BUDGET_KEY => vec![SUBJECT_ATTENTION_CONSUMER.into()],
            CONSTITUTION_MODE_KEY => vec![SUBJECT_CONSTITUTION_CONSUMER.into()],
            _ => self.consumers(),
        }
    }

    fn apply(&self, change: &ConfigChange, desired: &Value) -> Result<ConfigApplyOutcome> {
        match change.logical_key.as_str() {
            MAX_OUTPUT_TOKENS_KEY => {
                let cap = parse_max_output_tokens(desired).map_err(ConfigApplyRefusal::new)?;
                let observation = self.store.seal_config_object(
                    &json!({
                        "schema_version": 1,
                        "namespace": SUBJECT_NAMESPACE,
                        "logical_key": MAX_OUTPUT_TOKENS_KEY,
                        "change_id": change.change_id,
                        "desired_revision": change.desired_revision,
                        "live_value": cap,
                        "observed_at": chrono::Utc::now(),
                    }),
                    "config-observation",
                ).map_err(ConfigApplyRefusal::new)?;
                *self.max_output_tokens.write() = cap;
                *self.max_output_tokens_error.write() = None;
                let desc = cap
                    .map(|n| format!("{n} tokens"))
                    .unwrap_or_else(|| "unlimited (backend-governed)".into());
                let detail = format!("subject max_output_tokens is now {desc}");
                Ok(ConfigApplyOutcome {
                    adopted: vec![ConfigAdoption {
                        consumer_id: SUBJECT_INFERENCE_CONSUMER.into(),
                        adopted_revision: change.desired_revision,
                        adopted_at_commit: change.updated_commit,
                        detail: detail.clone(),
                    }],
                    observation_refs: vec![observation],
                    detail,
                })
            }
            ATTENTION_BUDGET_KEY => {
                let (max_events, idle_wait_ms) =
                    parse_attention_budget(desired).map_err(ConfigApplyRefusal::new)?;
                let live_value = json!({
                    "max_events_per_step": max_events,
                    "idle_wait_ms": idle_wait_ms,
                });
                let observation = self.store.seal_config_object(
                    &json!({
                        "schema_version": 1,
                        "namespace": SUBJECT_NAMESPACE,
                        "logical_key": ATTENTION_BUDGET_KEY,
                        "change_id": change.change_id,
                        "desired_revision": change.desired_revision,
                        "live_value": live_value,
                        "observed_at": chrono::Utc::now(),
                    }),
                    "config-observation",
                ).map_err(ConfigApplyRefusal::new)?;
                *self.attention_budget.write() = (max_events, idle_wait_ms);
                *self.attention_budget_error.write() = None;
                let detail = format!(
                    "subject attention defaults set to max_events_per_step={max_events}, idle_wait_ms={idle_wait_ms}ms"
                );
                Ok(ConfigApplyOutcome {
                    adopted: vec![ConfigAdoption {
                        consumer_id: SUBJECT_ATTENTION_CONSUMER.into(),
                        adopted_revision: change.desired_revision,
                        adopted_at_commit: change.updated_commit,
                        detail: detail.clone(),
                    }],
                    observation_refs: vec![observation],
                    detail,
                })
            }
            CONSTITUTION_MODE_KEY => {
                let mode = parse_constitution_mode(desired).map_err(ConfigApplyRefusal::new)?;
                let live_value = serde_json::to_value(mode)?;
                let observation = self.store.seal_config_object(
                    &json!({
                        "schema_version": 1,
                        "namespace": SUBJECT_NAMESPACE,
                        "logical_key": CONSTITUTION_MODE_KEY,
                        "change_id": change.change_id,
                        "desired_revision": change.desired_revision,
                        "live_value": live_value,
                        "observed_at": chrono::Utc::now(),
                    }),
                    "config-observation",
                ).map_err(ConfigApplyRefusal::new)?;
                *self.constitution_mode.write() = mode;
                *self.constitution_mode_error.write() = None;
                let detail = format!("subject constitution_mode set to {live_value}");
                Ok(ConfigApplyOutcome {
                    adopted: vec![ConfigAdoption {
                        consumer_id: SUBJECT_CONSTITUTION_CONSUMER.into(),
                        adopted_revision: change.desired_revision,
                        adopted_at_commit: change.updated_commit,
                        detail: detail.clone(),
                    }],
                    observation_refs: vec![observation],
                    detail,
                })
            }
            other => Err(ConfigApplyRefusal::new(anyhow::anyhow!(
                "unknown subject runtime key '{other}'"
            ))
            .into()),
        }
    }
}

/// Real workspace tools profile (`tools.workspace` unit record in Node).
/// Changes persist to Node's installation record and are adopted on the next
/// process start (never swapping editor dialect under a running child).
pub struct WorkspaceProfileNamespace {
    store: Arc<Store>,
    data_dir: PathBuf,
}

impl WorkspaceProfileNamespace {
    pub fn new(store: Arc<Store>, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            store,
            data_dir: data_dir.into(),
        }
    }

    fn read_profile(&self) -> Result<Value> {
        let Some(node) = Node::open_inspect(&self.data_dir.join("node"))? else {
            return Ok(json!({
                "enabled": false,
                "editor": "replace",
                "root": Value::Null,
            }));
        };
        let Some(record) = node.installed_unit_fact(crate::workspace_tools::UNIT_ID)? else {
            return Ok(json!({
                "enabled": false,
                "editor": "replace",
                "root": Value::Null,
            }));
        };
        let mut cfg = record.descriptor.config.clone();
        if let Some(obj) = cfg.as_object_mut() {
            obj.remove("cognition");
        }
        let parsed = serde_json::from_value::<WorkspaceToolsConfig>(cfg).ok();
        let editor = parsed
            .as_ref()
            .map(|c| match c.editor {
                EditorMode::Replace => "replace",
                EditorMode::Hashline => "hashline",
            })
            .unwrap_or("replace");
        let root = parsed.map(|c| c.root.display().to_string());
        Ok(json!({
            "enabled": record.enabled,
            "editor": editor,
            "root": root,
        }))
    }
}

fn parse_workspace_profile(desired: &Value) -> Result<(bool, EditorMode, Option<PathBuf>)> {
    let obj = desired
        .as_object()
        .context("workspace profile must be a JSON object with enabled, editor, and root")?;
    for key in obj.keys() {
        ensure!(
            matches!(key.as_str(), "enabled" | "editor" | "root"),
            "workspace profile contains unknown field '{key}'"
        );
    }
    let enabled = obj
        .get("enabled")
        .and_then(Value::as_bool)
        .context("workspace profile 'enabled' must be a boolean")?;
    let editor_str = obj
        .get("editor")
        .and_then(Value::as_str)
        .unwrap_or("replace");
    let editor: EditorMode = serde_json::from_value(json!(editor_str))
        .context("workspace profile 'editor' must be 'replace' or 'hashline'")?;
    let root = match obj.get("root") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => {
            let path = PathBuf::from(s.trim());
            ensure!(path.is_absolute(), "workspace root must be an absolute path");
            let canonical = std::fs::canonicalize(&path)
                .with_context(|| format!("workspace root '{}' does not exist", path.display()))?;
            ensure!(
                canonical.is_dir(),
                "workspace root '{}' is not a directory",
                canonical.display()
            );
            Some(canonical)
        }
        _ => bail!("workspace profile 'root' must be an absolute directory path or null"),
    };
    if enabled {
        ensure!(
            root.is_some(),
            "workspace profile requires a valid absolute 'root' directory when enabled is true"
        );
    }
    Ok((enabled, editor, root))
}

impl ConfigNamespaceHandler for WorkspaceProfileNamespace {
    fn descriptor(&self) -> ConfigNamespace {
        let key_schema = ConfigKeySchema {
            key: WORKSPACE_PROFILE_KEY.into(),
            title: "Workspace Tool Profile".into(),
            description: "Host workspace file tools package (workspace.read/search/create/edit). Changes persist to the Node unit record and take effect on the next process start.".into(),
            value_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["enabled", "editor"],
                "properties": {
                    "enabled": { "type": "boolean", "default": false },
                    "editor": { "type": "string", "enum": ["replace", "hashline"], "default": "replace" },
                    "root": { "type": ["string", "null"], "default": null }
                }
            }),
            control: "object".into(),
            default_value: json!({ "enabled": false, "editor": "replace", "root": null }),
            unit: None,
            options: vec![
                ConfigSelectOption {
                    value: json!("replace"),
                    label: "Replace".into(),
                    description: Some("Exact string search/replace edit dialect".into()),
                },
                ConfigSelectOption {
                    value: json!("hashline"),
                    label: "Hashline".into(),
                    description: Some("Content-hashed line-addressed edit dialect".into()),
                },
            ],
            application: Some(ConfigApplication::RestartService),
            read_only: false,
            subject_writable: true,
        };
        descriptor(
            WORKSPACE_NAMESPACE,
            vec![key_schema],
            WORKSPACE_CONTRACT,
            ConfigApplication::RestartService,
            "workspace",
            "Workspace Tools",
            "Host workspace file tools configuration stored in Node's tools.workspace unit. Adopted at next process start so running children keep a stable tool catalog.",
        )
    }

    fn read(&self) -> Result<Value> {
        self.read_profile()
    }

    fn consumers(&self) -> Vec<String> {
        vec![WORKSPACE_CONSUMER.into()]
    }

    fn apply(&self, change: &ConfigChange, desired: &Value) -> Result<ConfigApplyOutcome> {
        let (enabled, editor, root) =
            parse_workspace_profile(desired).map_err(ConfigApplyRefusal::new)?;
        let config_json = match root.clone() {
            Some(root_path) => serde_json::to_value(WorkspaceToolsConfig {
                root: root_path,
                editor,
            })?,
            None => Value::Null,
        };
        let manifest = json!({
            "id": crate::workspace_tools::UNIT_ID,
            "contract": "shenko.workspace-tools/1",
            "implementation_digest": implementation_digest()?,
            "application": "restart_process",
            "default_editor": "replace",
            "profiles": {
                "replace": ["workspace.read", "workspace.search", "workspace.create", "workspace.edit.replace"],
                "hashline": ["workspace.read", "workspace.search", "workspace.create", "workspace.edit.hashline"],
            },
        });
        let artifact = serde_json::to_vec(&manifest)?;
        let digest = Digest::blake3(&artifact);
        let revision = digest.hex().to_owned();
        let mut node = crate::node_sync::open_node(&self.data_dir, &self.store)?;
        node.handle_unit_request(UnitRequest::Import {
            export: UnitExport {
                schema: UNIT_SCHEMA,
                root_unit_id: crate::workspace_tools::UNIT_ID.into(),
                root_revision: Some(revision.clone()),
                root_artifact_digest: Some(digest.clone()),
                origin_node: None,
                enabled,
                packages: vec![UnitPackage {
                    unit: UnitDescriptor {
                        unit_id: crate::workspace_tools::UNIT_ID.into(),
                        kind: UnitKind::Code,
                        revision,
                        artifact_digest: digest,
                        provides: vec!["cap.workspace.files/1".into()],
                        dependencies: Vec::new(),
                        config: config_json,
                        applicability: None,
                    },
                    artifact_base64: B64_STD.encode(&artifact),
                    evidence: Vec::new(),
                    resolved_dependencies: None,
                }],
            },
            package_root: self
                .data_dir
                .join("workspace-tool-units")
                .to_string_lossy()
                .into_owned(),
            enable: Some(enabled),
        })?;
        let live_read = self.read_profile()?;
        let observation = self.store.seal_config_object(
            &json!({
                "schema_version": 1,
                "change_id": change.change_id,
                "desired_revision": change.desired_revision,
                "saved_profile": live_read,
                "note": "persisted to Node tools.workspace record; adopted on next process start",
            }),
            "config-observation",
        )?;
        let detail = format!(
            "workspace tool profile persisted to Node (enabled={enabled}, editor={:?}); takes effect on next process start",
            editor
        );
        // Honest restart_service semantics: saved to Node, not adopted by the running process.
        Ok(ConfigApplyOutcome {
            adopted: Vec::new(),
            observation_refs: vec![observation],
            detail,
        })
    }
}

/// Read-only live activation & generation facts from Store (`shenko.update`).
pub struct UpdateStateNamespace {
    store: Arc<Store>,
    data_dir: PathBuf,
}

impl UpdateStateNamespace {
    pub fn new(store: Arc<Store>, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            store: store.read_view(),
            data_dir: data_dir.into(),
        }
    }
}

impl ConfigNamespaceHandler for UpdateStateNamespace {
    fn descriptor(&self) -> ConfigNamespace {
        let key_schema = ConfigKeySchema {
            key: UPDATE_STATE_KEY.into(),
            title: "Activation & Slot State".into(),
            description: "Read-only durable A/B slot selector, active generation and activation history. Self-updates run through the update.control task contract.".into(),
            value_schema: json!({ "type": "object" }),
            control: "json".into(),
            default_value: Value::Null,
            unit: None,
            options: Vec::new(),
            application: Some(ConfigApplication::GenerationHandoff),
            read_only: true,
            subject_writable: false,
        };
        descriptor(
            UPDATE_NAMESPACE,
            vec![key_schema],
            UPDATE_CONTRACT,
            ConfigApplication::GenerationHandoff,
            "update",
            "Self-Update & Generations",
            "Read-only view of the durable A/B slot activation selector and generation history. Mutations go through update.control.",
        )
    }

    fn read(&self) -> Result<Value> {
        let agent_id = self.store.get_existing_agent_id()?;
        let selector = match agent_id {
            Some(id) => self.store.activation_selector(id)?,
            None => None,
        };
        let records = match agent_id {
            Some(id) => self.store.activation_records(id)?,
            None => Vec::new(),
        };
        let live_slot = shenko_update::slots::resolve_live_slot(&self.data_dir)
            .ok()
            .flatten()
            .map(|p| p.display().to_string());
        Ok(json!({
            "live_slot": live_slot,
            "selector": selector,
            "activation_count": records.len(),
            "latest_activation": records.last(),
        }))
    }

    fn consumers(&self) -> Vec<String> {
        vec!["shenko-update.activation".into()]
    }

    fn apply(&self, _change: &ConfigChange, _desired: &Value) -> Result<ConfigApplyOutcome> {
        Err(ConfigApplyRefusal::new(anyhow::anyhow!(
            "shenko.update/activation_state is read-only; use update.control for A/B activation or rollback"
        ))
        .into())
    }
}

/// Read-only non-secret summary of installed channel runtime facts (`shenko.channels`).
/// Strictly excludes credentials, access tokens, secrets, and raw cookies.
pub struct ChannelsRuntimeNamespace(pub Arc<Store>);

impl ConfigNamespaceHandler for ChannelsRuntimeNamespace {
    fn descriptor(&self) -> ConfigNamespace {
        let key_schema = ConfigKeySchema {
            key: CHANNELS_CAPABILITIES_KEY.into(),
            title: "Installed Channel Runtime Summary".into(),
            description: "Read-only non-secret summary of active channel facts recorded in the ledger (providers, accounts, capability states). Credentials are never exposed.".into(),
            value_schema: json!({ "type": "object" }),
            control: "json".into(),
            default_value: Value::Null,
            unit: None,
            options: Vec::new(),
            application: Some(ConfigApplication::RestartService),
            read_only: true,
            subject_writable: false,
        };
        descriptor(
            CHANNELS_NAMESPACE,
            vec![key_schema],
            CHANNELS_CONTRACT,
            ConfigApplication::RestartService,
            "channels",
            "Channels & Messaging",
            "Non-secret runtime summary of channel capabilities and durable channel facts. Tokens and credentials stay strictly outside configuration APIs.",
        )
    }

    fn read(&self) -> Result<Value> {
        let facts = self.0.channel_facts(None, None, 64)?;
        let mut by_channel: std::collections::BTreeMap<String, Vec<Value>> =
            std::collections::BTreeMap::new();
        for fact in facts {
            by_channel.entry(fact.channel.clone()).or_default().push(json!({
                "account": fact.account,
                "kind": fact.kind,
                "state": fact.state,
                "revision": fact.revision,
            }));
        }
        Ok(json!({
            "channels": by_channel,
        }))
    }

    fn consumers(&self) -> Vec<String> {
        vec!["shenko-channels.runtime".into()]
    }

    fn apply(&self, _change: &ConfigChange, _desired: &Value) -> Result<ConfigApplyOutcome> {
        Err(ConfigApplyRefusal::new(anyhow::anyhow!(
            "shenko.channels/installed_capabilities is observational (read-only)"
        ))
        .into())
    }
}

/// Reference Store + Git memory plugin view provider.
///
/// Maps ledger `memory_entries` and their optional Git text projection into the
/// plugin-agnostic [`MemoryViewItem`] contract (`facets` + `file_mount`
/// `backing_link`) so `shenko-ui` stays completely independent of Git or any
/// concrete memory backend schema.
pub struct StoreGitMemoryViewProvider(pub Arc<Store>);

/// A note as its page shows it now: the subject may have edited it there.
fn as_on_its_page(mut note: shenko_store::MemoryEntry, passage: &shenko_store::MemorySection) -> shenko_store::MemoryEntry {
    if let Some(page) = &passage.page {
        note.git_path = Some(page.clone());
        if !note.content.contains(&passage.text) && !passage.text.starts_with(note.content.trim()) {
            note.content.clone_from(&passage.text);
        }
    }
    note
}

fn page_item(section: shenko_store::MemorySection) -> MemoryViewItem {
    let page = section.page.unwrap_or_default();
    MemoryViewItem {
        id: format!("{page}#{}", section.heading),
        kind: "page".into(),
        scope: "personal".into(),
        content: section.text,
        status: "current".into(),
        confidence: None,
        applicability: None,
        source: None,
        source_ref: None,
        record_revision: 0,
        created_at_ms: 0,
        superseded_by: None,
        supersedes: None,
        facets: Vec::new(),
        backing_link: Some(MemoryBackingLink {
            kind: "file_mount".into(),
            label: "在文件中查看".into(),
            mount_id: Some("mount:/memory".into()),
            relative_path: Some(page),
            ref_id: None,
        }),
    }
}

impl MemoryViewProvider for StoreGitMemoryViewProvider {
    fn descriptor(&self) -> MemoryProviderDescriptor {
        MemoryProviderDescriptor {
            id: "shenko.memory.store-git".into(),
            title: "Store + Git 知识库".into(),
            capabilities: vec![
                "search".into(),
                "scope_filter".into(),
                "kind_filter".into(),
                "retired_history".into(),
                "file_mount_link".into(),
            ],
        }
    }

    fn query(
        &self,
        agent_id: shenko_types::ids::EntityId,
        query: &MemoryViewQuery,
    ) -> Result<MemoryViewResult> {
        let filter = shenko_store::memory::MemoryQueryFilter {
            agent_id: Some(agent_id),
            knowledge_kinds: &query.kinds,
            scopes: &query.scopes,
            include_retired: query.include_retired,
        };
        // A passage the subject wrote on a page itself is no note.
        let found: Vec<Result<shenko_store::MemoryEntry, shenko_store::MemorySection>> =
            match query.text.as_deref().filter(|text| !text.trim().is_empty()) {
                None => self.0.query_memory(None, &filter, query.limit)?.into_iter().map(Ok).collect(),
                Some(text) => self
                    .0
                    .search_memory_sections(agent_id, text, &filter, query.limit)?
                    .into_iter()
                    .map(|hit| {
                        let note = hit.section.entry_id.map(|id| self.0.memory_entry(id)).transpose()?.flatten();
                        Ok(note.map(|note| as_on_its_page(note, &hit.section)).ok_or(hit.section))
                    })
                    .collect::<Result<_>>()?,
            };
        let summary = self.0.memory_summary_counts(agent_id)?;
        let items = found
            .into_iter()
            .map(|found| {
                let entry = match found {
                    Ok(entry) => entry,
                    Err(section) => return page_item(section),
                };
                let status = if entry.deleted {
                    "forgotten"
                } else if entry.superseded_by.is_some() {
                    "superseded"
                } else {
                    "current"
                };
                let mut facets = Vec::new();
                if let Some(commit) = entry.git_commit.as_deref() {
                    let short: String = commit.chars().take(12).collect();
                    facets.push(MemoryViewFacet {
                        label: "Git Commit".into(),
                        value: short,
                    });
                }
                if entry.record_revision > 0 {
                    facets.push(MemoryViewFacet {
                        label: "Revision".into(),
                        value: format!("r{}", entry.record_revision),
                    });
                }
                let backing_link = entry.git_path.map(|relative_path| MemoryBackingLink {
                    kind: "file_mount".into(),
                    label: "在文件中查看".into(),
                    mount_id: Some("mount:/memory".into()),
                    relative_path: Some(relative_path),
                    ref_id: entry.git_commit,
                });
                MemoryViewItem {
                    id: entry.entry_id.to_string(),
                    kind: entry.kind,
                    scope: entry.scope,
                    content: entry.content,
                    status: status.into(),
                    confidence: entry.confidence,
                    applicability: entry.applicability,
                    source: entry.source,
                    source_ref: entry.source_ref,
                    record_revision: entry.record_revision,
                    created_at_ms: entry.created_at_ms,
                    superseded_by: entry.superseded_by.map(|id| id.to_string()),
                    supersedes: entry.supersedes.map(|id| id.to_string()),
                    facets,
                    backing_link,
                }
            })
            .collect();
        Ok(MemoryViewResult {
            items,
            counts: MemoryViewEntryCounts {
                live_entries: summary.live_entries,
                retired_entries: summary.retired_entries,
            },
        })
    }
}

/// Pluggable bootstrap & runtime customization namespace for every cognition
/// unit supplied by any installed plugin pack (`provides.cognition`).
///
/// Discovers keys dynamically from Node's installed plugin packages — zero
/// hardcoded plugin names or unit IDs. Exposed in both first-run deterministic
/// setup UI (before a model is configured) and live runtime Settings UI /
/// `config.manage`, so the owner can choose, edit, replace, or skip initial
/// awareness units during bootstrap or at any later time.
#[cfg(feature = "compat-mcp")]
pub struct PluginCognitionNamespace {
    store: Arc<Store>,
    data_dir: PathBuf,
}

#[cfg(feature = "compat-mcp")]
impl PluginCognitionNamespace {
    pub fn new(store: Arc<Store>, data_dir: &Path) -> Self {
        Self {
            store,
            data_dir: data_dir.to_path_buf(),
        }
    }

    fn discovered_units(
        &self,
    ) -> Result<Vec<(String, shenko_awareness_core::CognitionPackage, Digest)>> {
        let Some(node) = Node::open_inspect(&self.data_dir.join("node"))? else {
            return Ok(Vec::new());
        };
        let (packages, _) = shenko_compat::package::installed_packages(&node)?;
        let mut by_unit: std::collections::BTreeMap<
            String,
            (String, shenko_awareness_core::CognitionPackage, Digest),
        > = std::collections::BTreeMap::new();
        for plugin in packages {
            if plugin.package.manifest.provides.cognition.is_empty() {
                continue;
            }
            let plugin_id = plugin.package.manifest.id.clone();
            if let Ok(units) =
                crate::runtime_cognition::plugin_cognition_packages(&plugin, &self.data_dir)
            {
                for (unit, digest) in units {
                    by_unit
                        .entry(unit.unit_id.clone())
                        .or_insert((plugin_id.clone(), unit, digest));
                }
            }
        }
        Ok(by_unit.into_values().collect())
    }

    fn read_unit_state(
        &self,
        unit_id: &str,
    ) -> Result<Option<(shenko_awareness_core::CognitionUnit, shenko_awareness_core::CognitionRead)>>
    {
        let Some(node) = Node::open_inspect(&self.data_dir.join("node"))? else {
            return Ok(None);
        };
        let catalog =
            shenko_awareness_core::CognitionCatalog::new(Arc::new(parking_lot::Mutex::new(node)));
        let Some(unit) = catalog.units()?.into_iter().find(|u| u.unit_id == unit_id) else {
            return Ok(None);
        };
        let read = catalog.read(&unit.unit_id, &unit.revision)?;
        Ok(Some((unit, read)))
    }
}

#[cfg(feature = "compat-mcp")]
fn plugin_cognition_value_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "enabled": { "type": "boolean" },
            "title": { "type": "string", "minLength": 1 },
            "capability_card": { "type": "string", "minLength": 1 },
            "why": { "type": ["string", "null"] },
            "cues": { "type": "array", "items": { "type": "string" } },
            "negative_cues": { "type": "array", "items": { "type": "string" } },
            "body": { "type": "string", "minLength": 1 }
        },
        "required": ["enabled"],
        "additionalProperties": false
    })
}

#[cfg(feature = "compat-mcp")]
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginCognitionPatch {
    enabled: bool,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    capability_card: Option<String>,
    #[serde(default)]
    why: Option<Option<String>>,
    #[serde(default)]
    cues: Option<Vec<String>>,
    #[serde(default)]
    negative_cues: Option<Vec<String>>,
    #[serde(default)]
    body: Option<String>,
}

#[cfg(feature = "compat-mcp")]
fn render_cognition_markdown(package: &shenko_awareness_core::CognitionPackage) -> Result<String> {
    let mut front = format!(
        "---\nid: {}\nversion: {}\nkind: {}\ntitle: {}\ncapability_card: {}\n",
        package.unit_id,
        package.revision,
        package.kind.as_str(),
        package.title,
        package.capability_card,
    );
    if let Some(why) = &package.why {
        front.push_str(&format!("why: {why}\n"));
    }
    if !package.cues.is_empty() {
        front.push_str(&format!("cues: {}\n", serde_json::to_string(&package.cues)?));
    }
    if !package.negative_cues.is_empty() {
        front.push_str(&format!(
            "negative_cues: {}\n",
            serde_json::to_string(&package.negative_cues)?
        ));
    }
    if !package.provenance_refs.is_empty() {
        front.push_str(&format!(
            "provenance: {}\n",
            serde_json::to_string(&package.provenance_refs)?
        ));
    }
    if !package.provides.is_empty() {
        front.push_str(&format!(
            "provides: {}\n",
            serde_json::to_string(&package.provides)?
        ));
    }
    front.push_str("---\n\n");
    front.push_str(package.body.trim());
    front.push('\n');
    Ok(front)
}

#[cfg(feature = "compat-mcp")]
impl ConfigNamespaceHandler for PluginCognitionNamespace {
    fn descriptor(&self) -> ConfigNamespace {
        let discovered = self.discovered_units().unwrap_or_default();
        let keys: Vec<ConfigKeySchema> = discovered
            .into_iter()
            .map(|(plugin_id, unit, _)| {
                let default_value = json!({
                    "enabled": unit.enabled,
                    "title": unit.title,
                    "capability_card": unit.capability_card,
                    "why": unit.why,
                    "cues": unit.cues,
                    "negative_cues": unit.negative_cues,
                    "body": unit.body,
                });
                ConfigKeySchema {
                    key: unit.unit_id.clone(),
                    title: format!("{} ({plugin_id})", unit.title),
                    description: format!(
                        "Plugin-supplied cognition unit `{}` from `{plugin_id}`. Toggle `enabled` to keep or skip it, or customize `title`, `capability_card`, `why`, `cues`, `negative_cues`, and `body` during bootstrap or runtime.",
                        unit.unit_id
                    ),
                    value_schema: plugin_cognition_value_schema(),
                    control: "object".into(),
                    default_value,
                    unit: None,
                    options: Vec::new(),
                    application: Some(ConfigApplication::HotReload),
                    read_only: false,
                    subject_writable: true,
                }
            })
            .collect();
        descriptor(
            PLUGIN_COGNITION_NAMESPACE,
            keys,
            PLUGIN_COGNITION_CONTRACT,
            ConfigApplication::HotReload,
            "cognition",
            "Cognition Packs & Values",
            "Customizable awareness/cognition units supplied by installed plugin packs. Toggle any unit on/off or edit its prose without altering kernel prompts; changes take effect on the next subject step and preserve immutable version history.",
        )
    }

    fn read(&self) -> Result<Value> {
        let discovered = self.discovered_units()?;
        let mut map = serde_json::Map::new();
        for (_, unit, _) in discovered {
            map.insert(unit.unit_id.clone(), self.read_key(&unit.unit_id)?);
        }
        Ok(Value::Object(map))
    }

    fn read_key(&self, logical_key: &str) -> Result<Value> {
        let discovered = self.discovered_units()?;
        let Some((plugin_id, bundled, _)) = discovered
            .into_iter()
            .find(|(_, unit, _)| unit.unit_id == logical_key)
        else {
            bail!("unknown plugin cognition unit {logical_key:?}");
        };
        if let Some((unit, read)) = self.read_unit_state(logical_key)? {
            Ok(json!({
                "enabled": unit.enabled,
                "title": unit.title,
                "capability_card": unit.capability_card,
                "why": unit.why,
                "cues": unit.cues,
                "negative_cues": unit.negative_cues,
                "body": read.body,
                "revision": unit.revision,
                "plugin_id": plugin_id,
            }))
        } else {
            Ok(json!({
                "enabled": false,
                "title": bundled.title,
                "capability_card": bundled.capability_card,
                "why": bundled.why,
                "cues": bundled.cues,
                "negative_cues": bundled.negative_cues,
                "body": bundled.body,
                "revision": bundled.revision,
                "plugin_id": plugin_id,
            }))
        }
    }

    fn validate_desired(&self, key: &str, value: &Value) -> Result<()> {
        let discovered = self.discovered_units()?;
        ensure!(
            discovered.iter().any(|(_, unit, _)| unit.unit_id == key),
            "unknown plugin cognition unit {key:?}"
        );
        let patch: PluginCognitionPatch = serde_json::from_value(value.clone())
            .context("plugin cognition value must be an object with boolean `enabled` and optional text fields")?;
        if let Some(title) = &patch.title {
            ensure!(!title.trim().is_empty(), "title must not be empty");
        }
        if let Some(card) = &patch.capability_card {
            ensure!(
                !card.trim().is_empty() && card.len() <= shenko_awareness_core::MAX_CARD_BYTES,
                "capability_card must be 1..={} bytes",
                shenko_awareness_core::MAX_CARD_BYTES
            );
        }
        if let Some(body) = &patch.body {
            ensure!(!body.trim().is_empty(), "body must not be empty");
        }
        Ok(())
    }

    fn consumers(&self) -> Vec<String> {
        vec!["shenko-awareness.cognition-catalog".into()]
    }

    fn apply(&self, change: &ConfigChange, desired: &Value) -> Result<ConfigApplyOutcome> {
        let unit_id = &change.logical_key;
        self.validate_desired(unit_id, desired)
            .map_err(ConfigApplyRefusal::new)?;
        let patch: PluginCognitionPatch =
            serde_json::from_value(desired.clone()).map_err(|e| ConfigApplyRefusal::new(e.into()))?;
        let discovered = self.discovered_units().map_err(ConfigApplyRefusal::new)?;
        let Some((plugin_id, bundled, _)) = discovered
            .into_iter()
            .find(|(_, unit, _)| unit.unit_id == *unit_id)
        else {
            return Err(ConfigApplyRefusal::new(anyhow::anyhow!(
                "unknown plugin cognition unit {unit_id:?}"
            ))
            .into());
        };
        let node = Arc::new(parking_lot::Mutex::new(
            crate::node_sync::open_node(&self.data_dir, &self.store)?,
        ));
        let catalog = shenko_awareness_core::CognitionCatalog::new(node);
        let cognition_root = shenko_awareness_core::cognition_package_root(&self.data_dir);

        let existing = catalog
            .units()?
            .into_iter()
            .find(|u| u.unit_id == *unit_id);
        let existing_read = match &existing {
            Some(unit) => Some(catalog.read(&unit.unit_id, &unit.revision)?),
            None => None,
        };

        let base_title = existing.as_ref().map(|u| u.title.clone()).unwrap_or_else(|| bundled.title.clone());
        let base_card = existing.as_ref().map(|u| u.capability_card.clone()).unwrap_or_else(|| bundled.capability_card.clone());
        let base_why = existing.as_ref().map(|u| u.why.clone()).unwrap_or_else(|| bundled.why.clone());
        let base_cues = existing.as_ref().map(|u| u.cues.clone()).unwrap_or_else(|| bundled.cues.clone());
        let base_negative_cues = existing.as_ref().map(|u| u.negative_cues.clone()).unwrap_or_else(|| bundled.negative_cues.clone());
        let base_body = existing_read.as_ref().map(|r| r.body.clone()).unwrap_or_else(|| bundled.body.clone());

        let next_title = patch.title.unwrap_or_else(|| base_title.clone());
        let next_card = patch.capability_card.unwrap_or_else(|| base_card.clone());
        let next_why = patch.why.unwrap_or_else(|| base_why.clone());
        let next_cues = patch.cues.unwrap_or_else(|| base_cues.clone());
        let next_negative_cues = patch.negative_cues.unwrap_or_else(|| base_negative_cues.clone());
        let next_body = patch.body.unwrap_or_else(|| base_body.clone());

        let content_changed = next_title != base_title
            || next_card != base_card
            || next_why != base_why
            || next_cues != base_cues
            || next_negative_cues != base_negative_cues
            || next_body != base_body;

        let effective_revision = if existing.is_none() && !content_changed {
            let mut pkg = bundled;
            pkg.enabled = patch.enabled;
            catalog.install(&pkg, &cognition_root)?;
            pkg.revision
        } else if content_changed {
            let mut provenance = existing
                .as_ref()
                .map(|u| u.provenance_refs.clone())
                .unwrap_or_else(|| bundled.provenance_refs.clone());
            if !provenance.iter().any(|p| p == "owner:bootstrap-customize") {
                provenance.push("owner:bootstrap-customize".into());
            }
            let supersedes = existing
                .as_ref()
                .map(|prev| {
                    vec![shenko_awareness_core::SupersedesRef {
                        revision: prev.revision.clone(),
                        artifact_digest: prev.artifact_digest.clone(),
                        reason: Some("customized via shenko.plugin-cognition".into()),
                    }]
                })
                .unwrap_or_default();
            let revision = format!("custom-r{}", change.desired_revision);
            let mut pkg = shenko_awareness_core::CognitionPackage {
                unit_id: unit_id.clone(),
                kind: existing.as_ref().map(|u| u.kind).unwrap_or(bundled.kind),
                revision: revision.clone(),
                title: next_title,
                capability_card: next_card,
                why: next_why,
                cues: next_cues,
                negative_cues: next_negative_cues,
                applicability: existing.as_ref().and_then(|u| u.applicability.clone()).or(bundled.applicability),
                knowledge: existing.as_ref().map(|u| u.knowledge.clone()).unwrap_or(bundled.knowledge),
                provenance_refs: provenance,
                learning: None,
                supersedes,
                provides: existing.as_ref().map(|u| u.provides.clone()).unwrap_or(bundled.provides),
                dependencies: Vec::new(),
                body: next_body,
                entry_text: String::new(),
                enabled: patch.enabled,
            };
            pkg.entry_text = render_cognition_markdown(&pkg)?;
            catalog.install(&pkg, &cognition_root)?;
            revision
        } else {
            catalog.set_enabled(unit_id, patch.enabled)?;
            existing.map(|u| u.revision).unwrap_or(bundled.revision)
        };

        let observation = self.store.seal_config_object(
            &json!({
                "schema_version": 1,
                "namespace": PLUGIN_COGNITION_NAMESPACE,
                "logical_key": unit_id,
                "plugin_id": plugin_id,
                "revision": effective_revision,
                "enabled": patch.enabled,
                "content_changed": content_changed,
                "observed_at": chrono::Utc::now(),
            }),
            "config-observation",
        )?;
        let detail = format!(
            "{unit_id}@{effective_revision} (from {plugin_id}) enabled={} content_changed={content_changed}",
            patch.enabled
        );
        Ok(ConfigApplyOutcome {
            adopted: vec![ConfigAdoption {
                consumer_id: "shenko-awareness.cognition-catalog".into(),
                adopted_revision: change.desired_revision,
                adopted_at_commit: change.updated_commit,
                detail: detail.clone(),
            }],
            observation_refs: vec![observation],
            detail,
        })
    }
}

/// Register the pluggable cognition-pack bootstrap namespace so first-run setup
/// UI (before a model is configured) and live runtime both allow customizing
/// plugin-supplied awareness units.
pub fn register_bootstrap_cognition_namespace(
    config: &shenko_ui::config_service::ConfigService,
    store: &Arc<Store>,
    data_dir: &Path,
) {
    #[cfg(feature = "compat-mcp")]
    config.register(Arc::new(PluginCognitionNamespace::new(
        Arc::clone(store),
        data_dir,
    )));
    #[cfg(not(feature = "compat-mcp"))]
    {
        let _ = (config, store, data_dir);
    }
}

/// Register the full default set of runtime configuration namespaces and the
/// installed reference memory plugin's view provider (zero secret material).
pub fn register_runtime_namespaces(
    config: &shenko_ui::config_service::ConfigService,
    store: &Arc<Store>,
    data_dir: &Path,
) {
    config.register(Arc::new(QuotaNamespace(Arc::clone(store))));
    config.register(Arc::new(SubjectRuntimeNamespace::open(Arc::clone(store))));
    config.register(Arc::new(WorkspaceProfileNamespace::new(
        Arc::clone(store),
        data_dir,
    )));
    config.register(Arc::new(UpdateStateNamespace::new(
        Arc::clone(store),
        data_dir,
    )));
    config.register(Arc::new(ChannelsRuntimeNamespace(store.read_view())));
    register_bootstrap_cognition_namespace(config, store, data_dir);
    config.register_memory_view(Arc::new(StoreGitMemoryViewProvider(Arc::clone(store))));
}

#[cfg(test)]
#[path = "policy_config_tests.rs"]
mod tests;
