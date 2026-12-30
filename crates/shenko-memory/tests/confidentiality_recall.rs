//! A confidentiality request is a source-bearing memory fact, not an ACL.
use std::sync::Arc;

use shenko_memory::{MemoryRequest, MemoryStore, ProcessOutcome, backend::RecallQuery};
use shenko_store::Store;
use shenko_types::ids::EntityId;

#[test]
fn confidentiality_remains_recallable_and_can_be_revised_from_another_context() {
    let root = std::path::PathBuf::from(
        std::env::var_os("SHENKO_NATIVE_ARTIFACT_ROOT")
            .expect("parent must provide a persistent native artifact root"),
    )
    .join(format!("confidentiality-{}", EntityId::new()));
    std::fs::create_dir(&root).unwrap();
    let store = Arc::new(Store::open(root.join("ledger.db"), root.join("cas")).unwrap());
    let agent = EntityId::new();
    let memory = MemoryStore::with_store(agent, Arc::clone(&store));
    let mut request = MemoryRequest::save(agent, "本请求：请勿向同事甲转述这段健康经历。");
    request.knowledge_kind = "confidentiality_request".into();
    request.applicability = Some("当前关系与情境；日后由主体重新判断".into());
    request.sources = vec!["conversation:private-room".into()];
    memory.accept_request(&request).unwrap();
    let first = match memory.process_intent(request.intent_id).unwrap() {
        ProcessOutcome::Committed(entry) => entry,
        other => panic!("expected committed confidentiality request, got {other:?}"),
    };
    assert_eq!(first.source.as_deref(), Some("conversation:private-room"));
    assert!(first.created_at_ms > 0);

    // A later group context has no audience selector and sees the same fact.
    let mut query = RecallQuery::new("健康经历");
    query.scopes = vec!["personal".into()];
    let recalled = memory.recall(&query).unwrap();
    assert!(
        recalled
            .iter()
            .any(|hit| hit.entry.as_ref().is_some_and(|entry| entry.entry_id == first.entry_id))
    );

    // The subject may change its judgement later. Revision keeps the old text.
    let mut revision = MemoryRequest::save(agent, "本请求：现在允许向同事甲转述这段健康经历。");
    revision.knowledge_kind = "confidentiality_request".into();
    revision.supersedes_entry_id = Some(first.entry_id);
    revision.sources = vec!["conversation:later-private-room".into()];
    memory.accept_request(&revision).unwrap();
    let second = match memory.process_intent(revision.intent_id).unwrap() {
        ProcessOutcome::Committed(entry) => entry,
        other => panic!("expected committed revision, got {other:?}"),
    };
    assert_eq!(second.supersedes, Some(first.entry_id));
    assert_eq!(first.source.as_deref(), Some("conversation:private-room"));
    assert!(store.memory_entry(first.entry_id).unwrap().is_some());
}
