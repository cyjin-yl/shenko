//! BuildProvider -
//! Independent build workspace, cargo/git operations, isolated WASI plugin builds,
//! and host dirty-worktree preservation provenance.
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use shenko_types::ids::EntityId;
use shenko_types::object::Digest;
use tokio::process::Command;
use tracing::{info, warn};

/// Subdirectory beneath a build target root that holds per-attempt exclusive
/// build outputs so parallel or repeated builds never collide or reuse dirty trees.
pub const OWNED_PLUGIN_BUILDS_DIR: &str = ".shenko-builds";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildWorkspace {
    pub workspace_id: String,
    pub base_repo: PathBuf,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub created_at: DateTime<Utc>,
}

/// Immutable observation of the host repository's worktree before/after an
/// isolated plugin build, proving the host's dirty changes were never touched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostWorktreeSnapshot {
    pub head_sha: String,
    /// BLAKE3 digest of `git status --porcelain=v1 -z --untracked-files=all`.
    pub status_porcelain_digest: Digest,
    pub dirty: bool,
}

/// Request describing an isolated WASI preview1 plugin build inside a worktree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasiPluginBuildSpec {
    pub plugin_name: String,
    pub version: String,
    pub package: Option<String>,
    pub binary_name: String,
    pub target: String,
    pub release: bool,
    /// Optional explicit parent directory under which `.shenko-builds/<build_id>`
    /// is allocated exclusively for this build.
    pub target_parent: Option<PathBuf>,
    pub extra_args: Vec<String>,
}

impl WasiPluginBuildSpec {
    pub fn new(
        plugin_name: impl Into<String>,
        version: impl Into<String>,
        binary_name: impl Into<String>,
    ) -> Self {
        Self {
            plugin_name: plugin_name.into(),
            version: version.into(),
            package: None,
            binary_name: binary_name.into(),
            target: "wasm32-wasip1".into(),
            release: true,
            target_parent: None,
            extra_args: Vec::new(),
        }
    }
}

/// Provenance receipt of an isolated WASI preview1 plugin build.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasiPluginBuildReceipt {
    pub build_id: EntityId,
    pub workspace_id: String,
    pub branch: String,
    pub worktree_path: PathBuf,
    pub owned_target_dir: PathBuf,
    pub artifact_path: PathBuf,
    pub artifact_digest: Digest,
    pub artifact_sha256: String,
    pub artifact_bytes: u64,
    pub imports: Vec<String>,
    pub host_before: HostWorktreeSnapshot,
    pub host_after: HostWorktreeSnapshot,
    pub host_worktree_preserved: bool,
    pub worktree_head_sha: String,
    pub built_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildResult {
    pub workspace_id: String,
    pub branch: String,
    pub artifact_paths: Vec<PathBuf>,
    pub cargo_check_passed: bool,
    pub test_passed: bool,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub built_at: DateTime<Utc>,
    pub source_sha: Option<String>,
}

impl BuildResult {
    pub fn success(&self) -> bool {
        self.cargo_check_passed && self.exit_code == 0
    }
}

pub struct BuildProvider {
    pub repo_root: PathBuf,
    pub worktree_parent: Option<PathBuf>,
}

impl BuildProvider {
    pub fn new(repo_root: PathBuf) -> Self {
        Self {
            repo_root,
            worktree_parent: None,
        }
    }

    /// Place isolated git worktrees beneath `parent` (e.g. a tmpfs directory)
    /// instead of the system temp root.
    pub fn with_worktree_parent(mut self, parent: PathBuf) -> Self {
        self.worktree_parent = Some(parent);
        self
    }

    pub async fn current_sha(&self) -> Result<String> {
        git_rev_parse_head(&self.repo_root).await
    }

    /// Observe the host repository's HEAD and exact porcelain status without
    /// mutating anything, so isolated builds can prove they preserved dirty edits.
    pub async fn snapshot_host_worktree(&self) -> Result<HostWorktreeSnapshot> {
        let head_sha = git_rev_parse_head(&self.repo_root).await?;
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["status", "--porcelain=v1", "-z", "--untracked-files=all"])
            .output()
            .await
            .context("git status on host repo failed to spawn")?;
        ensure!(
            out.status.success(),
            "git status on host repo failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(HostWorktreeSnapshot {
            head_sha,
            status_porcelain_digest: Digest::blake3(&out.stdout),
            dirty: !out.stdout.is_empty(),
        })
    }

    pub async fn create_worktree(&self, branch: &str, base: &str) -> Result<BuildWorkspace> {
        let workspace_id = format!("wt-{}", EntityId::new());
        let parent = self
            .worktree_parent
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("shenko-build"));
        std::fs::create_dir_all(&parent)?;
        let worktree_path = parent.join(&workspace_id);

        let out = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "add", "-b", branch])
            .arg(&worktree_path)
            .arg(base)
            .output()
            .await?;

        if !out.status.success() {
            return Err(anyhow!(
                "git worktree add failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        info!(workspace_id=%workspace_id, branch=%branch, "worktree created");
        Ok(BuildWorkspace {
            workspace_id,
            base_repo: self.repo_root.clone(),
            worktree_path,
            branch: branch.to_string(),
            created_at: Utc::now(),
        })
    }

    /// Allocate a fresh, exclusive `<canonical_target_parent>/.shenko-builds/<build_id>`
    /// directory. Never reuses an existing directory.
    pub fn allocate_owned_build_dir(target_parent: &Path) -> Result<(EntityId, PathBuf)> {
        std::fs::create_dir_all(target_parent)?;
        let canonical_parent = std::fs::canonicalize(target_parent)?;
        let builds_root = canonical_parent.join(OWNED_PLUGIN_BUILDS_DIR);
        std::fs::create_dir_all(&builds_root)?;
        let build_id = EntityId::new();
        let owned_dir = builds_root.join(build_id.to_string());
        std::fs::DirBuilder::new()
            .recursive(false)
            .create(&owned_dir)
            .with_context(|| {
                format!(
                    "create exclusive build output directory {}",
                    owned_dir.display()
                )
            })?;
        Ok((build_id, owned_dir))
    }

    /// Build a real WASI preview1 plugin in `workspace` using Cargo with an
    /// exclusive `.shenko-builds/<build_id>` target dir, verifying ABI, exact
    /// digests, and host worktree preservation.
    pub async fn build_wasi_plugin(
        &self,
        workspace: &BuildWorkspace,
        spec: &WasiPluginBuildSpec,
    ) -> Result<WasiPluginBuildReceipt> {
        let host_before = self.snapshot_host_worktree().await?;
        let target_parent = spec
            .target_parent
            .clone()
            .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
            .unwrap_or_else(|| workspace.worktree_path.join("target"));
        let (build_id, owned_target_dir) = Self::allocate_owned_build_dir(&target_parent)?;

        let cargo = std::env::var_os("CARGO")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("cargo"));
        let mut cmd = Command::new(&cargo);
        cmd.arg("build")
            .arg("--message-format=json-render-diagnostics")
            .arg("--target")
            .arg(&spec.target)
            .arg("--target-dir")
            .arg(&owned_target_dir)
            .arg("--bin")
            .arg(&spec.binary_name);
        if spec.release {
            cmd.arg("--release");
        }
        if let Some(pkg) = &spec.package {
            cmd.arg("-p").arg(pkg);
        }
        cmd.args(&spec.extra_args);
        cmd.current_dir(&workspace.worktree_path);

        let out = cmd
            .output()
            .await
            .context("cargo build for WASI plugin failed to spawn")?;
        if !out.status.success() {
            bail!(
                "WASI plugin cargo build failed (exit {:?}): {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let mut matching = Vec::new();
        for line in out.stdout.split(|byte| *byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_slice::<serde_json::Value>(line) else {
                continue;
            };
            if msg.get("reason").and_then(|v| v.as_str()) != Some("compiler-artifact") {
                continue;
            }
            if msg
                .get("target")
                .and_then(|t| t.get("name"))
                .and_then(|n| n.as_str())
                != Some(spec.binary_name.as_str())
            {
                continue;
            }
            if let Some(exec) = msg.get("executable").and_then(|v| v.as_str()) {
                matching.push(PathBuf::from(exec));
            }
        }
        ensure!(
            matching.len() == 1,
            "WASI plugin build produced {} matching executables for `{}` (expected exactly 1)",
            matching.len(),
            spec.binary_name
        );
        self.verify_isolated_wasi_artifact(
            workspace,
            build_id,
            &owned_target_dir,
            &matching[0],
            host_before,
        )
        .await
    }

    /// Verify a built WASI preview1 artifact located strictly inside an
    /// exclusive `.shenko-builds/<build_id>` directory, inspect its real WASM
    /// imports/ABI, compute blake3 + sha256 identities, and prove the host
    /// repository's dirty worktree remained untouched.
    pub async fn verify_isolated_wasi_artifact(
        &self,
        workspace: &BuildWorkspace,
        build_id: EntityId,
        owned_target_dir: &Path,
        artifact_path: &Path,
        host_before: HostWorktreeSnapshot,
    ) -> Result<WasiPluginBuildReceipt> {
        let canonical_owned = std::fs::canonicalize(owned_target_dir)?;
        let canonical_artifact = std::fs::canonicalize(artifact_path).with_context(|| {
            format!("canonicalize built WASI artifact {}", artifact_path.display())
        })?;
        ensure!(
            canonical_artifact.starts_with(&canonical_owned),
            "WASI plugin artifact {} escaped exclusive build directory {}",
            canonical_artifact.display(),
            canonical_owned.display()
        );
        ensure!(
            canonical_owned
                .file_name()
                .and_then(|name| name.to_str())
                == Some(build_id.to_string().as_str()),
            "owned build directory {} does not match build_id {build_id}",
            canonical_owned.display()
        );

        let (artifact_digest, artifact_sha256, artifact_bytes) = {
            let mut file = std::fs::File::open(&canonical_artifact)?;
            let mut reader = std::io::BufReader::with_capacity(
                shenko_wasm::artifact::ARTIFACT_STREAM_BUFFER,
                &mut file,
            );
            shenko_wasm::artifact::stream_identity(&mut reader)?
        };
        let bytes = std::fs::read(&canonical_artifact)?;
        ensure!(
            bytes.len() as u64 == artifact_bytes && Digest::blake3(&bytes) == artifact_digest,
            "WASI artifact changed during provenance verification"
        );
        let inspection = shenko_wasm::inspect_module(&bytes)?;
        ensure!(
            inspection.abi == shenko_wasm::ToolAbi::WasiPreview1 && inspection.runnable,
            "built WASI artifact is not runnable wasi_preview1: abi={} detail={:?}",
            inspection.abi.name(),
            inspection.detail
        );

        let host_after = self.snapshot_host_worktree().await?;
        let host_worktree_preserved = host_before == host_after;
        ensure!(
            host_worktree_preserved,
            "host repository worktree changed during isolated plugin build (before={host_before:?}, after={host_after:?})"
        );
        let worktree_head_sha = git_rev_parse_head(&workspace.worktree_path).await?;

        Ok(WasiPluginBuildReceipt {
            build_id,
            workspace_id: workspace.workspace_id.clone(),
            branch: workspace.branch.clone(),
            worktree_path: workspace.worktree_path.clone(),
            owned_target_dir: canonical_owned,
            artifact_path: canonical_artifact,
            artifact_digest,
            artifact_sha256,
            artifact_bytes,
            imports: inspection.imports,
            host_before,
            host_after,
            host_worktree_preserved,
            worktree_head_sha,
            built_at: Utc::now(),
        })
    }

    pub async fn cargo_check(&self, workspace: &BuildWorkspace) -> Result<BuildResult> {
        let out = Command::new("cargo")
            .args(["check", "--workspace"])
            .current_dir(&workspace.worktree_path)
            .output()
            .await?;
        let sha = self.current_sha().await.ok();
        Ok(BuildResult {
            workspace_id: workspace.workspace_id.clone(),
            branch: workspace.branch.clone(),
            artifact_paths: vec![],
            cargo_check_passed: out.status.success(),
            test_passed: false,
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            exit_code: out.status.code().unwrap_or(-1),
            built_at: Utc::now(),
            source_sha: sha,
        })
    }

    pub async fn cargo_build(&self, workspace: &BuildWorkspace) -> Result<BuildResult> {
        let out = Command::new("cargo")
            .args(["build", "--release", "--bin", "shenko"])
            .current_dir(&workspace.worktree_path)
            .output()
            .await?;
        let sha = self.current_sha().await.ok();
        let artifact = workspace.worktree_path.join("target/release/shenko");
        Ok(BuildResult {
            workspace_id: workspace.workspace_id.clone(),
            branch: workspace.branch.clone(),
            artifact_paths: if artifact.exists() {
                vec![artifact]
            } else {
                vec![]
            },
            cargo_check_passed: out.status.success(),
            test_passed: false,
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            exit_code: out.status.code().unwrap_or(-1),
            built_at: Utc::now(),
            source_sha: sha,
        })
    }

    pub async fn cargo_test(
        &self,
        workspace: &BuildWorkspace,
        package: Option<&str>,
    ) -> Result<BuildResult> {
        let mut args = vec!["test"];
        if let Some(pkg) = package {
            args.extend(["-p", pkg]);
        }
        let out = Command::new("cargo")
            .args(&args)
            .current_dir(&workspace.worktree_path)
            .output()
            .await?;
        let sha = self.current_sha().await.ok();
        Ok(BuildResult {
            workspace_id: workspace.workspace_id.clone(),
            branch: workspace.branch.clone(),
            artifact_paths: vec![],
            cargo_check_passed: out.status.success(),
            test_passed: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            exit_code: out.status.code().unwrap_or(-1),
            built_at: Utc::now(),
            source_sha: sha,
        })
    }

    pub async fn remove_worktree(&self, workspace: &BuildWorkspace) -> Result<()> {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&workspace.worktree_path)
            .output()
            .await?;
        if !out.status.success() {
            warn!(
                "worktree remove failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        info!(workspace_id=%workspace.workspace_id, "worktree removed");
        Ok(())
    }

    pub async fn apply_patch(&self, workspace: &BuildWorkspace, patch: &str) -> Result<bool> {
        use std::io::Write;
        let tmp = std::env::temp_dir().join(format!("{}.patch", workspace.workspace_id));
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(patch.as_bytes())?;
        drop(f);
        let out = Command::new("git")
            .arg("apply")
            .arg(&tmp)
            .current_dir(&workspace.worktree_path)
            .output()
            .await?;
        let _ = std::fs::remove_file(&tmp);
        Ok(out.status.success())
    }
}

async fn git_rev_parse_head(repo: &Path) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .await
        .context("git rev-parse HEAD failed to spawn")?;
    ensure!(
        out.status.success(),
        "git rev-parse HEAD failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}
