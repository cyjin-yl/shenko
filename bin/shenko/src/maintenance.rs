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
    memory_documents::{MemoryDocumentAdmission, document_id_from_body, is_valid_document_path},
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
        let unknown = store.seal_local_boundary(&database)?;
        File::open(&database)?.sync_all()?;
        boundary["backup_digest"] = json!(Store::boundary_backup_digest(&database)?);
        File::open(&backup)?.sync_all()?;
        let mut source = boundary.clone();
        source["unknown_effects"] = json!(unknown);
        source["old_version"] = json!(tree.tree_revision);
        source["old_head"] = json!(tree.head_commit);
        source["before"] = json!(String::from_utf8(current.body.clone())?);
        let staged = backup.join("request.json");
        let mut request = File::create_new(&staged)?;
        request.write_all(&serde_json::to_vec(&boundary)?)?;
        request.sync_all()?;
        fs::hard_link(staged, &marker)?;
        File::open(&root)?.sync_all()?;
        let revision = review(&source)?;
        ensure!(
            revision.operation_id == operation
                && revision.before.as_bytes() == current.body
                && revision.before != revision.after
                && document_id_from_body(revision.after.as_bytes())
                    == document_id_from_body(&current.body),
            "stale or out-of-scope revision"
        );
        source["after"] = json!(revision.after);
        verify_projection(&docs, agent)?;
        ensure!(
            git.health()?.head == tree.head_commit,
            "changed document head"
        );
        owner.verify_path(&root)?;
        node.check_fencing(&fence)?;
        store.validate_installation_permit(&permit)?;
        let admission = docs.submit(&MemoryDocumentChangeRequest {
            operation_id: operation,
            agent_id: agent,
            branch_id: branch,
            op: "revise".into(),
            expected_head: tree.head_commit.clone(),
            summary: source.to_string(),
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
    } else {
        ensure!(
            resume.is_some()
                && tree.head_commit == git.health()?.head
                && fs::read(file)? == current.body,
            "old projection mismatch"
        );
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
        assert!(attempt(None).unwrap_err().to_string().contains("singleton"));
        assert!(!root.join(OFFLINE_FENCE).exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
