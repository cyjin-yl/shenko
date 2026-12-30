//! Offline single-document revision. Custody lasts through the last Git and
//! Store write. Only an explicit second invocation can remove the durable fence.
use crate::{node_sync, runtime_owner::RuntimeOwner};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use shenko_memory::{
    GitKnowledgeStore, MemoryDocumentChangeRequest, MemoryDocumentFileChange,
    MemoryDocumentPublishOutcome, MemoryDocumentStore,
};
use shenko_store::{
    memory_documents::{
        MemoryDocumentAdmission, MemoryDocumentIntentState, document_id_from_body,
        is_valid_document_path,
    },
    store::{Store, StorePublication},
};
use shenko_types::{
    ids::EntityId,
    installation::{InstallationDomain, OFFLINE_FENCE},
    subject::{SubjectMode, SubjectStepState},
};
use std::{
    fs::{self, File},
    io::{BufRead, Write},
    path::Path,
    sync::Arc,
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    operation_id: EntityId,
    before: String,
    after: String,
}

pub(super) fn run(
    root: &Path,
    path: String,
    reason: String,
    resume: Option<EntityId>,
) -> Result<()> {
    let result = maintain(root, path, reason, resume, |request| {
        println!("{request}");
        std::io::stdout().flush()?;
        let line = std::io::stdin()
            .lock()
            .lines()
            .next()
            .context("no revision supplied")??;
        Ok(serde_json::from_str(&line)?)
    })?;
    println!("{result}");
    Ok(())
}

#[cfg(unix)]
fn operator(root: &Path) -> Result<u32> {
    use std::os::unix::fs::MetadataExt;
    let metadata = root.metadata()?;
    // SAFETY: geteuid has no arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        metadata.uid() == uid && metadata.mode() & 0o022 == 0,
        "private installation owner required"
    );
    Ok(uid)
}
#[cfg(not(unix))]
fn operator(_: &Path) -> Result<u32> {
    anyhow::bail!("offline owner unavailable")
}

fn verify_projection(docs: &MemoryDocumentStore, agent: EntityId) -> Result<()> {
    for record in docs.list(agent, false)? {
        let file = docs.root().join(&record.path);
        ensure!(file.canonicalize()? == file, "aliased document");
        let current = docs
            .read_current(agent, &record.path)?
            .context("missing document")?;
        ensure!(
            current.record == record && fs::read(file)? == current.body,
            "divergent document projection"
        );
    }
    Ok(())
}



fn maintain(
    root: &Path,
    path: String,
    reason: String,
    resume: Option<EntityId>,
    review: impl FnOnce(&Value) -> Result<Revision>,
) -> Result<Value> {
    ensure!(
        is_valid_document_path(&path)
            && path.ends_with(".md")
            && path != "SOUL.md"
            && !reason.trim().is_empty(),
        "expected a memory document and reason"
    );
    let root = root.canonicalize()?;
    let uid = operator(&root)?;
    let owner = RuntimeOwner::try_acquire(&root)?;
    let marker = root.join(OFFLINE_FENCE);
    let publication = StorePublication::acquire(root.join("cas"))?;
    let permit = Arc::new(
        InstallationDomain::open(&root)?
            .try_acquire_offline()?
            .context("installation writer active")?,
    );
    ensure!(
        marker.try_exists()? == resume.is_some(),
        "check pending maintenance before continuing"
    );
    let db = crate::runtime_bootstrap::installation_db_path(&root)?;
    ensure!(db.is_file(), "installed database required");
    let mut store = Store::open_under(db, &publication, Some(&permit))?;
    store.validate_installation_permit(&permit)?;
    let agent = store.get_existing_agent_id()?.context("subject required")?;
    let (head, step) = store.load_subject(agent)?;
    ensure!(
        matches!(head.mode, SubjectMode::Active | SubjectMode::Paused)
            && step.state == SubjectStepState::Planned
            && step.active_request_id.is_none()
            && step.active_attempt_id.is_none()
            && step.input_plan_ref.is_none()
            && head.next_step_id == step.step_id
            && head.branch_id == step.branch_id
            && head.committed_step_no.checked_add(1) == Some(step.step_no)
            && head.controller_epoch == step.controller_epoch
            && head.software_generation == step.software_generation,
        "no committed subject boundary"
    );
    let branch = EntityId(head.branch_id.0);
    let node = shenko_node::Node::open_under(&root.join("node"), Some(&permit))?;
    let identity = node_sync::bound_subject_identity(&store)?.context("unbound subject")?;
    let config = node
        .member_configuration()?
        .context("membership unavailable")?;
    let fence = node.fencing_token()?.context("no current fence")?;
    ensure!(
        node.is_primary()?
            && identity.agent_id == agent
            && identity.branch_id == branch
            && node.local_identity()?.as_ref() == Some(&identity)
            && config.revision == 1
            && config.members == [fence.leader_id]
            && config.joint_new.is_none()
            && node.pending_joint_proposal()?.is_none()
            && node.sync_peers()?.is_empty()
            && node.branches()?.iter().all(|b| b.merged.is_some()),
        "exclusive singleton authority unproven"
    );
    let mut options = node_sync::cognition_report_options(&root);
    ensure!(
        store.cognition_peer_statuses(&options)?.is_empty(),
        "replication peer present"
    );
    let operation = resume.unwrap_or_default();
    let mut boundary = json!({"operation_id":operation,"operator_uid":uid,"reason":reason,"path":path,
        "installation":store.ledger.ledger_id(),"agent":agent,"branch":branch,"generation":head.software_generation,
        "controller_epoch":head.controller_epoch,"node_fence":fence,"step_no":step.step_no,"step_id":step.step_id,
        "parent":head.committed_at,"subject_authored":false});
    let backup = root.join(format!("maintenance-{operation}"));
    let archive = backup.join("original.archive");
    let database = backup.join("boundary.db");
    let export = if resume.is_none() {
        ensure!(
            store
                .pending_memory_document_intents(agent, None, 1)?
                .is_empty(),
            "unsettled document writer"
        );
        crate::runtime_bootstrap::create_data_directory(&backup)?;
        options.local_boundary_preserved = true;
        let export = store.export_cognition_under(&options, &publication, Some(&permit))?;
        ensure!(
            export.manifest.blocking_gaps().is_empty(),
            "incomplete original closure"
        );
        let mut file = File::create_new(&archive)?;
        export.write_archive(&mut file)?;
        file.sync_all()?;
        Some(export.manifest.fingerprint.clone())
    } else {
        None
    };
    let original = shenko_store::cognition_archive::read_archive(
        &mut File::open(&archive)?,
        |_, _| Ok(()),
        &mut Vec::new(),
        &mut None,
    )?;
    ensure!(
        original.blocking_gaps().is_empty()
            && original.agent_id == Some(agent)
            && original.source_ledger_id == store.ledger.ledger_id()
            && export.is_none_or(|expected| expected == original.fingerprint),
        "original readback failed"
    );
    boundary["original"] = json!(original.fingerprint);
    if resume.is_some() {
        boundary["backup_digest"] = json!(Store::boundary_backup_digest(&database)?);
        ensure!(
            serde_json::from_slice::<Value>(&fs::read(&marker)?)? == boundary,
            "maintenance owner, scope, control or backup changed"
        );
    }
    store.reserve_documents(publication, permit.clone())?;
    let store = Arc::new(store);
    let git = Arc::new(GitKnowledgeStore::open(root.join("memory"))?);
    let docs = MemoryDocumentStore::open(store.clone(), git.clone())?;
    let tree = docs.tree_state()?;
    let current = docs
        .read_current(agent, &path)?
        .context("existing document required")?;
    ensure!(
        current.record.path == path && !current.record.retired,
        "not a current document"
    );
    let file = docs.root().join(&path);
    ensure!(file.canonicalize()? == file, "aliased document");
    if resume.is_none() {
        ensure!(
            tree.head_commit.is_some()
                && tree.head_commit == git.health()?.head
                && fs::read(&file)? == current.body,
            "divergent projection"
        );
        verify_projection(&docs, agent)?;
        docs.verify_clean_worktree()?;
        let unknown = store.seal_local_boundary(&database)?;
        File::open(&database)?.sync_all()?;
        boundary["backup_digest"] = json!(Store::boundary_backup_digest(&database)?);
        File::open(&backup)?.sync_all()?;
        let before_text = String::from_utf8(current.body.clone())?;
        let before_digest = shenko_types::object::Digest::blake3(&current.body).to_string();
        let mut review_request = boundary.clone();
        review_request["unknown_effects"] = json!(unknown);
        review_request["old_version"] = json!(tree.tree_revision);
        review_request["old_head"] = json!(tree.head_commit);
        review_request["before_digest"] = json!(before_digest);
        review_request["before"] = json!(before_text);
        let staged = backup.join("request.json");
        let mut request = File::create_new(&staged)?;
        request.write_all(&serde_json::to_vec(&boundary)?)?;
        request.sync_all()?;
        fs::hard_link(staged, &marker)?;
        File::open(&root)?.sync_all()?;
        let revision = review(&review_request)?;
        ensure!(
            revision.operation_id == operation
                && revision.before.as_bytes() == current.body
                && revision.before != revision.after
                && document_id_from_body(revision.after.as_bytes())
                    == document_id_from_body(&current.body),
            "stale or out-of-scope revision"
        );
        verify_projection(&docs, agent)?;
        docs.verify_clean_worktree()?;
        ensure!(
            git.health()?.head == tree.head_commit,
            "changed document head"
        );
        owner.verify_path(&root)?;
        node.check_fencing(&fence)?;
        store.validate_installation_permit(&permit)?;
        let after_bytes = revision.after.as_bytes();
        let after_digest = shenko_types::object::Digest::blake3(after_bytes).to_string();
        // Seal full before/after diff into CAS so the first-request disclosure
        // notice stays bounded while retaining exact, verifiable provenance.
        let diff_payload = json!({
            "schema": "shenko.owner-maintenance-diff.v1",
            "operation_id": operation,
            "operator_uid": uid,
            "reason": review_request["reason"],
            "path": path,
            "old_version": tree.tree_revision,
            "old_head": tree.head_commit,
            "original": original.fingerprint,
            "unknown_effects": review_request["unknown_effects"],
            "before_digest": before_digest,
            "after_digest": after_digest,
            "before": revision.before,
            "after": revision.after,
        });
        let diff_bytes = serde_json::to_vec(&diff_payload)?;
        let diff_ref = store
            .cas
            .seal_object(
                &diff_bytes,
                "application/json",
                "owner-maintenance",
                "shenko.owner-maintenance-diff",
                1,
            )?
            .object;
        let diff_object_path = diff_ref
            .digest
            .canonical_blake3_hex()
            .map(|hex| format!("/objects/{hex}"));
        let mut summary = boundary.clone();
        summary["unknown_effects"] = review_request["unknown_effects"].clone();
        summary["old_version"] = json!(tree.tree_revision);
        summary["old_head"] = json!(tree.head_commit);
        summary["before_digest"] = json!(before_digest);
        summary["after_digest"] = json!(after_digest);
        summary["before_bytes"] = json!(current.body.len());
        summary["after_bytes"] = json!(after_bytes.len());
        summary["diff_ref"] = json!(diff_ref);
        if let Some(object_path) = diff_object_path {
            summary["diff_object_path"] = json!(object_path);
        }
        let admission = docs.submit(&MemoryDocumentChangeRequest {
            operation_id: operation,
            agent_id: agent,
            branch_id: branch,
            op: "revise".into(),
            expected_head: tree.head_commit.clone(),
            summary: summary.to_string(),
            sources: vec![original.fingerprint.to_string()],
            provenance: Some("owner_maintenance".into()),
            changes: vec![MemoryDocumentFileChange {
                path,
                content: Some(revision.after.into_bytes()),
                retired: false,
            }],
        })?;
        ensure!(
            matches!(admission, MemoryDocumentAdmission::Accepted { .. }),
            "revision not admitted"
        );
    }
    if let Some(intent) = store.memory_document_intent(operation)? {
        ensure!(
            intent.provenance.as_deref() == Some("owner_maintenance")
                && intent.agent_id == agent
                && intent.branch_id == branch
                && intent.op == "revise"
                && matches!(intent.payload.changes.as_slice(), [change] if change.path == current.record.path && change.content_digest.is_some())
                && intent.sources == [original.fingerprint.to_string()],
            "unexpected source"
        );
        match intent.state {
            MemoryDocumentIntentState::Failed | MemoryDocumentIntentState::Conflicted => {
                // Explicit recovery path for a persisted Failed/Conflicted intent:
                // only record/disclose the failure and lift the fence after verifying
                // the sealed old tree, clean worktree, control identity, and write custody.
                ensure!(
                    resume.is_some(),
                    "maintenance intent settled as {}; explicit --resume required",
                    intent.state.as_str()
                );
                let source: Value = serde_json::from_str(&intent.summary)?;
                ensure!(
                    tree.head_commit.as_deref() == Some(intent.expected_head.as_str())
                        && git.health()?.head.as_deref() == Some(intent.expected_head.as_str()),
                    "old tree head mismatch; refusing conflict recovery"
                );
                ensure!(
                    source["old_version"].as_u64() == Some(tree.tree_revision)
                        && source["old_head"].as_str() == Some(intent.expected_head.as_str()),
                    "sealed maintenance boundary mismatch"
                );
                if let Some(expected_before) = source["before_digest"].as_str() {
                    let actual_before =
                        shenko_types::object::Digest::blake3(&current.body).to_string();
                    ensure!(
                        actual_before == expected_before,
                        "old document digest mismatch; refusing conflict recovery"
                    );
                }
                ensure!(
                    fs::read(&file)? == current.body,
                    "old document bytes diverged; refusing conflict recovery"
                );
                verify_projection(&docs, agent)?;
                docs.verify_clean_worktree()?;
                owner.verify_path(&root)?;
                node.check_fencing(&fence)?;
                store.validate_installation_permit(&permit)?;
                let failure_notice = json!({
                    "owner_maintenance": source,
                    "outcome": intent.state.as_str(),
                    "failure_reason": intent.reason,
                    "committed": Value::Null,
                    "tree_revision": tree.tree_revision,
                    "head_commit": tree.head_commit,
                });
                store.record_maintenance_boundary_notice(
                    operation,
                    branch,
                    step.step_no,
                    &failure_notice.to_string(),
                )?;
            }
            MemoryDocumentIntentState::Accepted | MemoryDocumentIntentState::Committed => {
                let receipt = match docs.publish(operation)? {
                    MemoryDocumentPublishOutcome::Committed(receipt)
                    | MemoryDocumentPublishOutcome::Replayed(receipt) => receipt,
                    other => anyhow::bail!("maintenance blocked: {other:?}"),
                };
                let after = docs
                    .read_current(agent, &current.record.path)?
                    .context("missing revision")?;
                ensure!(
                    fs::read(&file)? == after.body
                        && git.health()?.head.as_ref() == Some(&receipt.head_commit)
                        && docs.tree_state()?.tree_revision == receipt.tree_revision,
                    "published projection mismatch"
                );
            }
            MemoryDocumentIntentState::Candidate => {
                anyhow::bail!("maintenance blocked: retained candidate is not admitted");
            }
        }
    } else {
        ensure!(
            resume.is_some()
                && tree.head_commit == git.health()?.head
                && fs::read(&file)? == current.body,
            "old projection mismatch"
        );
        docs.verify_clean_worktree()?;
    }
    verify_projection(&docs, agent)?;
    let notices = store.boundary_notices(branch, step.step_no)?;
    drop(docs);
    drop(git);
    drop(store);
    if resume.is_some() {
        owner.verify_path(&root)?;
        node.check_fencing(&fence)?;
        fs::remove_file(marker)?;
        File::open(&root)?.sync_all()?;
    }
    Ok(json!({"operation_id":operation,"resume_required":resume.is_none(),"receipts":notices}))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::runtime_bootstrap::{bootstrap_genesis, open_installation_store};
    #[test]
    fn maintenance_requires_custody_and_explicit_matching_resume() -> Result<()> {
        let root = std::env::temp_dir().join(format!("maintenance-{}", EntityId::new()));
        let store = Arc::new(open_installation_store(&root)?);
        let home = shenko_seed::Bootstrap::new(shenko_seed::SeedConfig {
            data_dir: root.clone(),
            ..Default::default()
        })
        .prepare(store.ledger.ledger_id())?;
        let agent = bootstrap_genesis(
            &store,
            None,
            &home.manifest,
            &shenko_seed::ModelProfile::from_env(),
        )?;
        drop(home);
        node_sync::establish_primary_for_control(
            &root,
            &store,
            &tokio_util::sync::CancellationToken::new(),
        )?
        .context("no primary")?;
        let (head, step) = store.load_subject(agent)?;
        let branch = EntityId(head.branch_id.0);
        let docs = MemoryDocumentStore::open(
            store.clone(),
            Arc::new(GitKnowledgeStore::open(root.join("memory"))?),
        )?;
        docs.ensure_default_entry(agent, branch)?;
        let old = docs.tree_state()?.tree_revision;
        let forged = docs.submit(&MemoryDocumentChangeRequest {
            operation_id: EntityId::new(),
            agent_id: agent,
            branch_id: branch,
            op: "revise".into(),
            expected_head: None,
            summary: String::new(),
            sources: vec![],
            provenance: Some("owner_maintenance".into()),
            changes: vec![MemoryDocumentFileChange {
                path: "MEMORY.md".into(),
                content: Some(b"fixture".to_vec()),
                retired: false,
            }],
        });
        assert!(matches!(forged, Err(error) if error.to_string().contains("offline custody")));
        assert_eq!(docs.tree_state()?.tree_revision, old);
        drop(docs);
        drop(store);
        let attempt = |id| {
            maintain(&root, "MEMORY.md".into(), "fixture".into(), id, |source| {
                let before = source["before"].as_str().context("before")?.to_owned();
                Ok(Revision {
                    operation_id: serde_json::from_value(source["operation_id"].clone())?,
                    after: format!("{before}\nfixture-567\n"),
                    before,
                })
            })
        };
        let owner = RuntimeOwner::try_acquire(&root)?;
        assert!(attempt(None).is_err());
        drop(owner);
        let domain = InstallationDomain::open(&root)?;
        let writer = domain.acquire()?;
        assert!(attempt(None).is_err());
        let commit = writer.release_for_commit();
        assert!(attempt(None).is_err());
        drop(commit);
        let mut interrupted = None;
        assert!(
            maintain(
                &root,
                "MEMORY.md".into(),
                "fixture".into(),
                None,
                |source| {
                    interrupted = Some(serde_json::from_value(source["operation_id"].clone())?);
                    anyhow::bail!("interrupted review")
                }
            )
            .is_err()
        );
        assert!(domain.acquire().is_err());
        assert_eq!(attempt(interrupted)?["receipts"], json!([]));
        let result = attempt(None)?;
        assert!(domain.acquire().is_err());
        assert!(attempt(Some(EntityId::new())).is_err());
        assert!(domain.acquire().is_err());
        let id = serde_json::from_value(result["operation_id"].clone())?;
        let backup = root.join(format!("maintenance-{id}/boundary.db"));
        let bytes = fs::read(&backup)?;
        fs::write(&backup, b"truncated")?;
        assert!(attempt(Some(id)).is_err());
        assert!(domain.acquire().is_err());
        fs::write(&backup, bytes)?;
        let resumed = attempt(Some(id))?;
        assert_eq!(resumed["receipts"], result["receipts"]);
        let store = open_installation_store(&root)?;
        let notices = store.boundary_notices(branch, step.step_no)?;
        assert_eq!(notices.len(), 1);
        let notice: Value = serde_json::from_str(&notices[0])?;
        assert_eq!(notice["owner_maintenance"]["subject_authored"], false);
        assert_eq!(notice["outcome"], "committed");
        assert!(notice["owner_maintenance"].get("before").is_none());
        assert!(notice["owner_maintenance"].get("after").is_none());
        let diff_ref: shenko_types::object::ObjectRef =
            serde_json::from_value(notice["owner_maintenance"]["diff_ref"].clone())?;
        let sealed_diff: Value = serde_json::from_slice(&store.cas.read_object(&diff_ref.digest)?)?;
        assert!(sealed_diff["after"].as_str().is_some_and(|s| s.contains("fixture-567")));
        assert_eq!(notice["committed"]["tree_revision"], old + 1);
        assert_eq!(store.load_subject(agent)?.1.step_id, step.step_id);
        assert!(store.boundary_notices(branch, step.step_no + 1)?.is_empty());
        drop(store);
        shenko_node::Node::open(&root.join("node"))?.register_sync_peer(
            &shenko_node::SyncPeer {
                node_id: EntityId::new(),
                ssh_target: "offline.invalid".into(),
                remote_binary: "shenko".into(),
                remote_data_dir: "/fixture".into(),
                workspaces: vec![],
                remote_workspace_root: None,
            },
        )?;
        assert!(attempt(None).err().is_some_and(|e| e.to_string().contains("singleton")));
        assert!(!root.join(OFFLINE_FENCE).exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn maintenance_conflict_recovery_verifies_old_tree_and_resumes_with_same_id() -> Result<()> {
        let root = std::env::temp_dir().join(format!("maintenance-conflict-{}", EntityId::new()));
        let store = Arc::new(open_installation_store(&root)?);
        let home = shenko_seed::Bootstrap::new(shenko_seed::SeedConfig {
            data_dir: root.clone(),
            ..Default::default()
        })
        .prepare(store.ledger.ledger_id())?;
        let agent = bootstrap_genesis(
            &store,
            None,
            &home.manifest,
            &shenko_seed::ModelProfile::from_env(),
        )?;
        drop(home);
        node_sync::establish_primary_for_control(
            &root,
            &store,
            &tokio_util::sync::CancellationToken::new(),
        )?
        .context("no primary")?;
        let (head, step) = store.load_subject(agent)?;
        let branch = EntityId(head.branch_id.0);
        let docs = MemoryDocumentStore::open(
            store.clone(),
            Arc::new(GitKnowledgeStore::open(root.join("memory"))?),
        )?;
        docs.ensure_default_entry(agent, branch)?;
        let original_body = docs
            .read_current(agent, "MEMORY.md")?
            .context("default MEMORY.md")?
            .body;
        drop(docs);
        drop(store);

        // 1) Pre-admission check catches untracked scratch.md created during review
        //    before any intent is admitted.
        let scratch = root.join("memory/scratch.md");
        let mut rejected_op = None;
        let pre_err = maintain(&root, "MEMORY.md".into(), "precheck".into(), None, |source| {
            rejected_op = Some(serde_json::from_value::<EntityId>(source["operation_id"].clone())?);
            fs::write(&scratch, b"unmanaged scratch
")?;
            let before = source["before"].as_str().context("before")?.to_owned();
            Ok(Revision {
                operation_id: rejected_op.ok_or_else(|| anyhow::anyhow!("missing rejected operation_id"))?,
                after: format!("{before}
never-admitted
"),
                before,
            })
        });
        assert!(
            pre_err.err().is_some_and(|e| e.to_string().contains("unmanaged worktree change")),
            "dirty worktree must be refused before admission"
        );
        // Clean scratch.md and resume the pre-admission interrupted run cleanly.
        fs::remove_file(&scratch)?;
        let cleaned = maintain(&root, "MEMORY.md".into(), "precheck".into(), rejected_op, |_| {
            anyhow::bail!("resume must not re-invoke review")
        })?;
        assert_eq!(cleaned["receipts"], json!([]));
        assert!(!root.join(OFFLINE_FENCE).exists());

        // 2) Persisted Conflicted intent recovery: simulate a persisted conflict,
        //    verify dirty/tampered-old-tree resumes are refused, then clean, reopen,
        //    and resume with the same ID to disclose failure and lift the fence.
        let mut conflicted_op = None;
        let _ = maintain(&root, "MEMORY.md".into(), "conflict-recovery".into(), None, |source| {
            conflicted_op = Some(serde_json::from_value::<EntityId>(source["operation_id"].clone())?);
            anyhow::bail!("pause after sealing fence and backup")
        });
        let op_id = conflicted_op.context("missing op_id")?;
        assert!(root.join(OFFLINE_FENCE).exists());

        // Admit the owner_maintenance intent under offline custody and drive a
        // persisted Conflicted publish by placing scratch.md right before publish.
        {
            let publication = StorePublication::acquire(root.join("cas"))?;
            let permit = Arc::new(
                InstallationDomain::open(&root)?
                    .try_acquire_offline()?
                    .context("offline permit")?,
            );
            let mut store = Store::open_under(
                crate::runtime_bootstrap::installation_db_path(&root)?,
                &publication,
                Some(&permit),
            )?;
            store.reserve_documents(publication, permit.clone())?;
            let store = Arc::new(store);
            let git = Arc::new(GitKnowledgeStore::open(root.join("memory"))?);
            let docs = MemoryDocumentStore::open(store.clone(), git.clone())?;
            let tree = docs.tree_state()?;
            let boundary: Value = serde_json::from_slice(&fs::read(root.join(OFFLINE_FENCE))?)?;
            let before_text = String::from_utf8(original_body.clone())?;
            let candidate_after = format!("{before_text}
uncommitted-candidate-567
");
            let diff_bytes = serde_json::to_vec(&json!({
                "before": before_text,
                "after": candidate_after,
            }))?;
            let diff_ref = store
                .cas
                .seal_object(
                    &diff_bytes,
                    "application/json",
                    "owner-maintenance",
                    "shenko.owner-maintenance-diff",
                    1,
                )?
                .object;
            let mut summary = boundary.clone();
            summary["unknown_effects"] = json!([]);
            summary["old_version"] = json!(tree.tree_revision);
            summary["old_head"] = json!(tree.head_commit);
            summary["before_digest"] =
                json!(shenko_types::object::Digest::blake3(&original_body).to_string());
            summary["diff_ref"] = json!(diff_ref);
            let admission = docs.submit(&MemoryDocumentChangeRequest {
                operation_id: op_id,
                agent_id: agent,
                branch_id: branch,
                op: "revise".into(),
                expected_head: tree.head_commit.clone(),
                summary: summary.to_string(),
                sources: vec![boundary["original"].as_str().ok_or_else(|| anyhow::anyhow!("missing original"))?.to_string()],
                provenance: Some("owner_maintenance".into()),
                changes: vec![MemoryDocumentFileChange {
                    path: "MEMORY.md".into(),
                    content: Some(candidate_after.into_bytes()),
                    retired: false,
                }],
            })?;
            assert!(matches!(admission, MemoryDocumentAdmission::Accepted { .. }));
            fs::write(&scratch, b"conflict trigger
")?;
            let publish = docs.publish(op_id)?;
            assert!(matches!(publish, MemoryDocumentPublishOutcome::Conflicted { .. }));
        }

        let domain = InstallationDomain::open(&root)?;
        // Normal startup is blocked by the fence while conflict is unresolved.
        assert!(domain.acquire().is_err());
        // Resume while scratch.md is still present must fail and keep the fence.
        assert!(
            maintain(&root, "MEMORY.md".into(), "conflict-recovery".into(), Some(op_id), |_| {
                anyhow::bail!("no review")
            })
            .is_err()
        );
        assert!(root.join(OFFLINE_FENCE).exists());

        // Remove scratch.md, but tamper with old MEMORY.md: resume must refuse when
        // the old tree no longer matches sealed bytes.
        fs::remove_file(&scratch)?;
        let memory_file = root.join("memory/MEMORY.md");
        fs::write(&memory_file, b"tampered old bytes
")?;
        assert!(
            maintain(&root, "MEMORY.md".into(), "conflict-recovery".into(), Some(op_id), |_| {
                anyhow::bail!("no review")
            })
            .is_err()
        );
        assert!(root.join(OFFLINE_FENCE).exists());

        // Restore exact old tree, reopen cleanly, and resume with the SAME op_id.
        fs::write(&memory_file, &original_body)?;
        let recovered = maintain(
            &root,
            "MEMORY.md".into(),
            "conflict-recovery".into(),
            Some(op_id),
            |_| anyhow::bail!("no review"),
        )?;
        assert_eq!(recovered["resume_required"], false);
        assert!(!root.join(OFFLINE_FENCE).exists());
        // Normal installation acquisition now succeeds again.
        drop(domain.acquire()?);

        // Verify failure disclosure is recorded and uncommitted candidate is invisible.
        let store = Arc::new(open_installation_store(&root)?);
        let docs = MemoryDocumentStore::open(
            store.clone(),
            Arc::new(GitKnowledgeStore::open(root.join("memory"))?),
        )?;
        let current = docs.read_current(agent, "MEMORY.md")?.context("MEMORY.md")?;
        assert_eq!(current.body, original_body);
        assert!(!String::from_utf8_lossy(&current.body).contains("uncommitted-candidate-567"));
        assert!(!fs::read_to_string(&memory_file)?.contains("uncommitted-candidate-567"));
        let notices = store.boundary_notices(branch, step.step_no)?;
        assert_eq!(notices.len(), 1);
        let notice: Value = serde_json::from_str(&notices[0])?;
        assert_eq!(notice["outcome"], "conflicted");
        assert!(notice["committed"].is_null());
        let diff_ref: shenko_types::object::ObjectRef =
            serde_json::from_value(notice["owner_maintenance"]["diff_ref"].clone())?;
        let sealed_diff: Value = serde_json::from_slice(&store.cas.read_object(&diff_ref.digest)?)?;
        assert!(sealed_diff["after"].as_str().is_some_and(|s| s.contains("uncommitted-candidate-567")));
        drop(docs);
        drop(store);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
