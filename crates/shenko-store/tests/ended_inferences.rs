use shenko_store::Store;
use shenko_types::ids::EntityId;

#[test]
fn an_ended_request_is_still_known_after_a_reopen() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (db, cas) = (dir.path().join("shenko.db"), dir.path().join("cas"));
    let request = EntityId::new();
    let samples = vec!["vllm:num_requests_running 0".to_owned()];
    Store::open(db.clone(), cas.clone())?.record_ended_inferences(&[(request, samples.clone())])?;
    let store = Store::open(db.clone(), cas.clone())?;
    assert_eq!(store.ended_inference(request)?, Some(samples));
    assert_eq!(store.ended_inference(EntityId::new())?, None);
    Ok(())
}
