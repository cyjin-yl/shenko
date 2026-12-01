//! Reusable library installation and environment-rollback path for WASI
//! preview1 self-plugins.
//!
//! This closes the gap between a built WASI artifact and the live runtime:
//! 1. Reads a bounded regular-file descriptor once and derives both blake3
//!    identity and sha256 provenance from those exact bytes.
//! 2. Inspects the actual binary WASM bytes via [`inspect_module`] so only
//!    real runnable `wasi_snapshot_preview1` modules are admitted, and checks
//!    declared capability requirements against actual observed imports.
//! 3. Seals the exact raw WASM bytes into [`Store::cas`] and immediately
//!    re-reads and verifies byte-for-byte digest equality, producing a CAS
//!    [`ObjectRef`] directly usable in `PluginArtifactBinding::StoreCas`.
//! 4. Imports the tool unit into [`Node`] (inline or chunked content-store),
//!    refusing conflicting bytes/capabilities under an existing version while
//!    remaining idempotent on identical bytes.
//! 5. Optionally pins & activates a new [`Node`] environment generation while
//!    recording `previous_environment_generation` so fault retirement can roll
//!    back cleanly without deleting historical CAS/unit evidence.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use shenko_node::{
    EnvironmentRoot, Node, PackageDeclaration, UNIT_SCHEMA, UnitDescriptor, UnitExport, UnitKind,
    UnitPackage, UnitRequest, UnitRetirementGuard,
};
use shenko_store::Store;
use shenko_types::object::{Digest, ObjectRef};

use crate::artifact::{
    ArtifactPointer, CasToolContentStore, ToolArtifactKind,
    ToolArtifactRef, stage_artifact_reader, stream_identity, validate_provenance,
};
use crate::tool::{
    TOOL_UNIT_PREFIX, ToolAbi, ToolDescriptor, ToolSource, declaration_import_problems,
    inspect_module, validate_tool_name,
};

/// The live native surface reads one finite regular module, never a device,
/// pipe or growing stream. Chunk storage still handles modules above Node's
/// inline limit; this cap bounds inspection and CAS verification memory.
pub const MAX_WASI_PLUGIN_BYTES: u64 = 256 * 1024 * 1024;

fn read_plugin_artifact(path: &Path) -> Result<Vec<u8>> {
    let before = std::fs::metadata(path)
        .with_context(|| format!("inspect WASI artifact path {}", path.display()))?;
    ensure!(before.is_file(), "TOOL_ARTIFACT_NOT_REGULAR: artifact must be a regular file");
    ensure!(before.len() <= MAX_WASI_PLUGIN_BYTES, "TOOL_ARTIFACT_TOO_LARGE: module exceeds {MAX_WASI_PLUGIN_BYTES} bytes");
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A path can be replaced with a FIFO between metadata and open.
        // Open without waiting, then check the actual descriptor's type.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut file = options.open(path)
        .with_context(|| format!("open WASI artifact {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "TOOL_ARTIFACT_NOT_REGULAR: opened artifact is not a regular file");
    ensure!(metadata.len() <= MAX_WASI_PLUGIN_BYTES, "TOOL_ARTIFACT_TOO_LARGE: module exceeds {MAX_WASI_PLUGIN_BYTES} bytes");
    let mut bytes = Vec::new();
    (&mut file).take(metadata.len() + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 == metadata.len() && file.metadata()?.len() == metadata.len(),
        "TOOL_ARTIFACT_CHANGED: module length changed during bounded read");
    Ok(bytes)
}

/// One verified WASI preview1 plugin installation request.
#[derive(Debug, Clone)]
pub struct WasiPluginInstallRequest {
    pub name: String,
    pub version: String,
    pub entrypoint: String,
    pub source: ToolSource,
    pub license: Option<String>,
    /// Optional expected blake3 content identity of the built artifact.
    pub expected_digest: Option<Digest>,
    /// Optional expected sha256 provenance digest of the built artifact.
    pub expected_sha256: Option<String>,
    /// Host path to the built `.wasm` binary.
    pub artifact_path: PathBuf,
    /// Declared package capability requirements (admitted against observed imports).
    pub capabilities: PackageDeclaration,
    /// When true, prepare and activate a locked Node environment generation
    /// pinning this tool version so `resolve_tool` selects it deterministically.
    pub sync_environment: bool,
}

/// Receipt returned after verifying CAS custody and installing the WASI unit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledWasiPlugin {
    pub name: String,
    pub version: String,
    pub unit_id: String,
    /// Exact Node unit identity (a chunk pointer for large modules).
    pub unit_artifact_digest: Digest,
    pub digest: Digest,
    pub sha256: String,
    pub bytes: u64,
    pub imports: Vec<String>,
    pub storage: ToolArtifactKind,
    pub capabilities: PackageDeclaration,
    /// Exact raw WASM bytes sealed and re-verified in the installation's CAS.
    pub cas_object: ObjectRef,
    /// Chunk manifest in CAS when the artifact exceeds `shenko_node::MAX_ARTIFACT_BYTES`.
    pub chunk_manifest: Option<ObjectRef>,
    /// True when the identical `(name, version, digest, capabilities)` unit was already present.
    pub already_present: bool,
    /// Active Node environment generation before this install updated it, if any.
    pub previous_environment_generation: Option<u64>,
    /// Active Node environment generation after this install, if synchronized.
    pub active_environment_generation: Option<u64>,
}

/// Verify a real WASI preview1 binary, seal and re-verify its exact bytes in
/// `store.cas`, import it into `node`, and optionally pin a locked environment
/// generation.
pub fn install_wasi_plugin(
    node: &mut Node,
    store: &Store,
    tools_root: &Path,
    request: &WasiPluginInstallRequest,
) -> Result<InstalledWasiPlugin> {
    validate_tool_name(&request.name)?;
    ensure!(
        !request.version.trim().is_empty(),
        "TOOL_VERSION_INVALID:{}: version cannot be empty",
        request.name
    );
    validate_provenance(request.expected_sha256.as_deref())?;
    if let Some(capabilities) = request.capabilities.capabilities() {
        capabilities.validate()?;
    }

    let bytes = read_plugin_artifact(&request.artifact_path)?;
    let (identity, sha256, length) = stream_identity(&mut bytes.as_slice())?;
    if let Some(expected) = &request.expected_digest {
        ensure!(
            expected == &identity,
            "TOOL_ARTIFACT_DIGEST_MISMATCH:{}: artifact blake3 {} differs from expected {}",
            request.name,
            identity,
            expected
        );
    }
    if let Some(expected) = request.expected_sha256.as_deref() {
        ensure!(
            expected.eq_ignore_ascii_case(&sha256),
            "TOOL_PROVENANCE_MISMATCH:{}: artifact sha256 {sha256} differs from expected {expected}",
            request.name
        );
    }

    let inspection = inspect_module(&bytes).with_context(|| {
        format!("inspect WASI artifact {}", request.artifact_path.display())
    })?;
    ensure!(
        inspection.abi == ToolAbi::WasiPreview1 && inspection.runnable,
        "TOOL_ABI_UNSUPPORTED:{}: expected runnable wasi_preview1, got {} ({:?})",
        request.name,
        inspection.abi.name(),
        inspection.detail
    );
    let declaration_problems =
        declaration_import_problems(&request.capabilities, &inspection.imports);
    ensure!(
        declaration_problems.is_empty(),
        "{}",
        declaration_problems.join("; ")
    );

    // Seal exact module bytes into CAS and re-read to prove exact byte/digest custody.
    let cas_object = store
        .cas
        .seal_object(
            &bytes,
            "application/wasm",
            "wasm-plugin",
            "wasi-preview1-module",
            1,
        )
        .map_err(|error| anyhow::anyhow!("seal WASI plugin artifact in CAS: {error}"))?
        .object;
    let verified_cas_bytes = store
        .cas
        .read_object(&cas_object.digest)
        .map_err(|error| anyhow::anyhow!("verify sealed WASI plugin artifact in CAS: {error}"))?;
    ensure!(
        cas_object.digest == identity
            && cas_object.bytes == length
            && verified_cas_bytes.len() as u64 == length
            && Digest::blake3(&verified_cas_bytes) == identity
            && verified_cas_bytes == bytes,
        "TOOL_CAS_VERIFICATION_FAILED:{}: CAS bytes or digest disagree with built artifact",
        request.name
    );

    let content = CasToolContentStore::new(&store.cas);
    let (unit_bytes, artifact, chunk_manifest) =
        if length <= shenko_node::MAX_ARTIFACT_BYTES as u64 {
            (
                bytes,
                ToolArtifactRef::node_inline(identity.clone(), length, Some(sha256.clone())),
                None,
            )
        } else {
            let staged = stage_artifact_reader(&content, &mut bytes.as_slice(), Some(sha256.clone()))?;
            ensure!(
                staged.digest == identity && staged.bytes == length,
                "TOOL_ARTIFACT_DIGEST_MISMATCH: staged chunked artifact disagrees with verified bytes"
            );
            let artifact = ToolArtifactRef::content_store(
                identity.clone(),
                staged.bytes,
                Some(sha256.clone()),
                staged.manifest.clone(),
            );
            let pointer = ArtifactPointer::new(artifact.clone());
            (pointer.to_bytes()?, artifact, Some(staged.manifest))
        };

    let normalized_capabilities = request.capabilities.normalized();
    let descriptor = ToolDescriptor {
        name: request.name.clone(),
        version: request.version.clone(),
        abi: ToolAbi::WasiPreview1,
        entrypoint: request.entrypoint.clone(),
        source: request.source.clone(),
        imports: inspection.imports.clone(),
        license: request.license.clone(),
        artifact: Some(artifact.clone()),
        capabilities: normalized_capabilities.clone(),
    };
    let unit_id = format!("{TOOL_UNIT_PREFIX}{}", request.name);
    let unit_digest = Digest::blake3(&unit_bytes);

    let mut already_present = false;
    for fact in node.tool_unit_facts()? {
        if fact.unit_id == unit_id {
            let recorded = fact
                .tool
                .get("version")
                .and_then(|version| version.as_str())
                .unwrap_or_default();
            if recorded == request.version {
                let existing = fact
                    .tool
                    .get("artifact")
                    .and_then(|artifact| artifact.get("digest"))
                    .and_then(|digest| digest.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| fact.artifact_digest.to_string());
                ensure!(
                    existing == identity.to_string(),
                    "TOOL_INSTALL_CONFLICT:{}@{}: a different artifact is already installed under this version",
                    request.name,
                    request.version
                );
                let recorded_descriptor: ToolDescriptor =
                    serde_json::from_value(fact.tool.clone()).with_context(|| {
                        format!("TOOL_RECORD_CORRUPT:{}: tool manifest", fact.unit_id)
                    })?;
                ensure!(
                    recorded_descriptor.capabilities.normalized() == normalized_capabilities,
                    "TOOL_INSTALL_CONFLICT:{}@{}: a different capability declaration is already installed under this version",
                    request.name,
                    request.version
                );
                already_present = true;
                if !fact.enabled {
                    node.handle_unit_request(UnitRequest::SetEnabled {
                        unit_id: unit_id.clone(),
                        enabled: true,
                    })?;
                }
                break;
            }
        }
    }

    if !already_present {
        let export = UnitExport {
            schema: UNIT_SCHEMA,
            root_unit_id: unit_id.clone(),
            root_revision: Some(request.version.clone()),
            root_artifact_digest: Some(unit_digest.clone()),
            origin_node: None,
            enabled: true,
            packages: vec![UnitPackage {
                unit: UnitDescriptor {
                    unit_id: unit_id.clone(),
                    kind: UnitKind::Code,
                    revision: request.version.clone(),
                    artifact_digest: unit_digest.clone(),
                    provides: vec![format!("tool:{}", request.name)],
                    dependencies: vec![],
                    config: serde_json::json!({ "tool": descriptor }),
                    applicability: None,
                },
                artifact_base64: encode_base64(&unit_bytes),
                evidence: vec![],
                resolved_dependencies: None,
            }],
        };
        node.handle_unit_request(UnitRequest::Import {
            export,
            package_root: tools_root.to_string_lossy().into_owned(),
            enable: Some(true),
        })?;
    }

    let previous_environment_generation = node
        .environment_selector()?
        .map(|selector| selector.generation);
    let active_environment_generation = if request.sync_environment {
        Some(sync_tool_environment(
            node,
            &unit_id,
            &request.version,
            &unit_digest,
        )?)
    } else {
        previous_environment_generation
    };

    Ok(InstalledWasiPlugin {
        name: request.name.clone(),
        version: request.version.clone(),
        unit_id,
        unit_artifact_digest: unit_digest,
        digest: identity,
        sha256,
        bytes: length,
        imports: inspection.imports,
        storage: artifact.kind,
        capabilities: normalized_capabilities,
        cas_object,
        chunk_manifest,
        already_present,
        previous_environment_generation,
        active_environment_generation,
    })
}

/// Atomically retire the original unit selection and optionally roll its
/// original environment back. `expected` must be captured before any await;
/// neither a later selector revision nor a later unit selection is adopted.
///
/// The unit's historical artifact bytes and metadata stay retained in Node and
/// CAS so prior receipts remain readable and verifiable.
pub fn retire_wasi_tool_unit(
    node: &mut Node,
    expected: &UnitRetirementGuard,
    rollback_environment_generation: Option<u64>,
) -> Result<()> {
    node.retire_unit_if_current(expected, rollback_environment_generation)?;
    Ok(())
}

fn sync_tool_environment(
    node: &mut Node,
    unit_id: &str,
    version: &str,
    unit_digest: &Digest,
) -> Result<u64> {
    let selector = node.environment_selector()?;
    let mut roots: Vec<EnvironmentRoot> = node
        .tool_unit_facts()?
        .into_iter()
        .filter(|fact| fact.enabled && fact.current && fact.unit_id.starts_with(TOOL_UNIT_PREFIX))
        .map(|fact| EnvironmentRoot {
            unit_id: fact.unit_id,
            revision: Some(fact.revision),
            artifact_digest: Some(fact.artifact_digest),
        })
        .collect();
    match roots.iter_mut().find(|root| root.unit_id == unit_id) {
        Some(root) => {
            root.revision = Some(version.to_owned());
            root.artifact_digest = Some(unit_digest.clone());
        }
        None => roots.push(EnvironmentRoot {
            unit_id: unit_id.to_owned(),
            revision: Some(version.to_owned()),
            artifact_digest: Some(unit_digest.clone()),
        }),
    }
    roots.sort_by(|left, right| left.unit_id.cmp(&right.unit_id));

    let prepared = node.handle_unit_request(UnitRequest::PrepareEnvironment { roots })?;
    let generation = prepared
        .get("generation")
        .and_then(|record| record.get("generation"))
        .and_then(serde_json::Value::as_u64)
        .context("prepared environment generation is missing its number")?;
    let unchanged = prepared
        .get("unchanged")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if !unchanged {
        let expected_revision = selector.map(|selector| selector.revision).unwrap_or(0);
        node.handle_unit_request(UnitRequest::ActivateEnvironment {
            generation,
            expected_revision,
        })?;
    }
    Ok(generation)
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::{resolve_tool, tool_module};
    use shenko_types::ids::EntityId;

    fn minimal_wasi_wasm(exit_code: i32) -> Vec<u8> {
        let src = format!(
            r#"(module
                (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
                (memory (export "memory") 1)
                (func (export "_start")
                    i32.const {exit_code}
                    call $exit)
            )"#
        );
        wat::parse_str(&src).expect("valid WASI WAT")
    }

    #[test]
    fn wasi_plugin_install_verifies_cas_bytes_pins_environment_and_rolls_back() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-wasm-install-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let result = (|| -> Result<()> {
            let store = Store::open(dir.join("shenko.db"), dir.join("cas"))?;
            let mut node = Node::open(&dir.join("node"))?;
            let tools_root = dir.join("tools");

            // A native caller cannot hand the installer an unbounded device,
            // FIFO or oversized sparse file while the lifecycle worker joins.
            let oversized = dir.join("oversized.wasm");
            std::fs::File::create(&oversized)?.set_len(MAX_WASI_PLUGIN_BYTES + 1)?;
            ensure!(read_plugin_artifact(&oversized).unwrap_err().to_string().contains("TOOL_ARTIFACT_TOO_LARGE"));
            #[cfg(unix)]
            {
                ensure!(read_plugin_artifact(Path::new("/dev/zero")).unwrap_err().to_string().contains("TOOL_ARTIFACT_NOT_REGULAR"));
                let fifo = dir.join("artifact.fifo");
                let fifo_name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes())?;
                // SAFETY: CString owns a terminated path for this one call.
                ensure!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) } == 0);
                ensure!(read_plugin_artifact(&fifo).unwrap_err().to_string().contains("TOOL_ARTIFACT_NOT_REGULAR"));
            }


            let v1_bytes = minimal_wasi_wasm(0);
            let v1_path = dir.join("calc-v1.wasm");
            std::fs::write(&v1_path, &v1_bytes)?;
            let v1_digest = Digest::blake3(&v1_bytes);

            let v1 = install_wasi_plugin(
                &mut node,
                &store,
                &tools_root,
                &WasiPluginInstallRequest {
                    name: "self-calc".into(),
                    version: "0.1.0".into(),
                    entrypoint: "/tools/self-calc".into(),
                    source: ToolSource {
                        uri: "local://self-plugin".into(),
                        release: "0.1.0".into(),
                        provenance: "source_build:test".into(),
                    },
                    license: Some("MIT".into()),
                    expected_digest: Some(v1_digest.clone()),
                    expected_sha256: None,
                    artifact_path: v1_path,
                    capabilities: PackageDeclaration::unrecorded(),
                    sync_environment: true,
                },
            )?;
            ensure!(v1.digest == v1_digest);
            ensure!(v1.cas_object.digest == v1_digest);
            ensure!(store.cas.read_object(&v1.cas_object.digest)? == v1_bytes);
            ensure!(v1.previous_environment_generation.is_none());
            ensure!(v1.active_environment_generation == Some(1));

            // Different bytes under the same name@version MUST fail with conflict.
            let bad_bytes = minimal_wasi_wasm(7);
            let bad_path = dir.join("calc-bad.wasm");
            std::fs::write(&bad_path, &bad_bytes)?;
            let conflict = install_wasi_plugin(
                &mut node,
                &store,
                &tools_root,
                &WasiPluginInstallRequest {
                    name: "self-calc".into(),
                    version: "0.1.0".into(),
                    entrypoint: "/tools/self-calc".into(),
                    source: ToolSource {
                        uri: "local://self-plugin".into(),
                        release: "0.1.0".into(),
                        provenance: "source_build:test".into(),
                    },
                    license: Some("MIT".into()),
                    expected_digest: None,
                    expected_sha256: None,
                    artifact_path: bad_path.clone(),
                    capabilities: PackageDeclaration::unrecorded(),
                    sync_environment: true,
                },
            )
            .expect_err("different bytes under existing version must conflict");
            ensure!(conflict.to_string().contains("TOOL_INSTALL_CONFLICT"));

            // Install v2 as a distinct version pinning environment generation 2.
            let v2 = install_wasi_plugin(
                &mut node,
                &store,
                &tools_root,
                &WasiPluginInstallRequest {
                    name: "self-calc".into(),
                    version: "0.2.0".into(),
                    entrypoint: "/tools/self-calc".into(),
                    source: ToolSource {
                        uri: "local://self-plugin".into(),
                        release: "0.2.0".into(),
                        provenance: "source_build:test".into(),
                    },
                    license: Some("MIT".into()),
                    expected_digest: None,
                    expected_sha256: None,
                    artifact_path: bad_path,
                    capabilities: PackageDeclaration::unrecorded(),
                    sync_environment: true,
                },
            )?;
            ensure!(v2.previous_environment_generation == Some(1));
            ensure!(v2.active_environment_generation == Some(2));
            let facts = node.tool_unit_facts()?;
            let (resolved, _) = resolve_tool(&facts, "self-calc")?;
            ensure!(resolved.version == "0.2.0");
            let (loaded_bytes, _) = tool_module(&node, &resolved)?;
            ensure!(loaded_bytes == bad_bytes);

            // A separate Node writer changes this unit without moving the
            // environment selector. The old retirement must not disable the
            // newly installed version or roll the original environment back.
            let stale = node.prepare_unit_retirement(&v2.unit_id)?;
            let mut other_node = Node::open(&dir.join("node"))?;
            install_wasi_plugin(
                &mut other_node, &store, &tools_root,
                &WasiPluginInstallRequest {
                    name: "self-calc".into(), version: "0.3.0".into(),
                    entrypoint: "/tools/self-calc".into(),
                    source: ToolSource { uri: "local://concurrent-writer".into(),
                        release: "0.3.0".into(), provenance: "controlled concurrent unit selection".into() },
                    license: None, expected_digest: Some(v1_digest.clone()), expected_sha256: None,
                    artifact_path: dir.join("calc-v1.wasm"),
                    capabilities: PackageDeclaration::unrecorded(), sync_environment: false,
                },
            )?;
            let stale_error = retire_wasi_tool_unit(&mut node, &stale, v2.previous_environment_generation)
                .expect_err("old selection must not retire a new current version");
            ensure!(stale_error.to_string().contains("UNIT_RETIRE_SELECTION_CHANGED"));
            let current = node.installed_unit_fact(&v2.unit_id)?.context("new version missing")?;
            ensure!(current.revision == "0.3.0" && current.enabled);
            ensure!(node.environment_selector()?.context("selector missing")?.generation == 2);

            // Explicitly restore the fixture's v2 environment, then prove an
            // enablement ABA also invalidates the monotonic unit fence.
            for generation in [1, 2] {
                let expected_revision = other_node.environment_selector()?.context("selector missing")?.revision;
                other_node.handle_unit_request(UnitRequest::ActivateEnvironment { generation, expected_revision })?;
            }
            let aba = node.prepare_unit_retirement(&v2.unit_id)?;
            for enabled in [false, true] {
                other_node.handle_unit_request(UnitRequest::SetEnabled { unit_id: v2.unit_id.clone(), enabled })?;
            }
            ensure!(retire_wasi_tool_unit(&mut node, &aba, v2.previous_environment_generation)
                .unwrap_err().to_string().contains("UNIT_RETIRE_SELECTION_CHANGED"));
            ensure!(node.installed_unit_fact(&v2.unit_id)?.context("restored unit missing")?.enabled);

            // Roll back to environment generation 1 and disable the faulted unit.
            let retirement = node.prepare_unit_retirement(&v2.unit_id)?;
            retire_wasi_tool_unit(&mut node, &retirement, v2.previous_environment_generation)?;
            let selector = node.environment_selector()?.context("environment selector missing")?;
            ensure!(selector.generation == 1);
            // Both CAS objects remain readable for historical receipt inspection.
            ensure!(store.cas.read_object(&v1.cas_object.digest)? == v1_bytes);
            ensure!(store.cas.read_object(&v2.cas_object.digest)? == bad_bytes);
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&dir);
        result
    }
}
