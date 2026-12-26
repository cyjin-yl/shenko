//! R117：身份 revision 持久、只追加，重开后可读，改名不换 agent_id。
use shenko_identity::DefaultIdentityPolicy;
use shenko_store::store::Store;
use shenko_types::identity::{IdentityChange, IdentitySource, NamingOrigin};
use shenko_types::ids::EntityId;

#[test]
fn identity_revisions_persist_and_reject_duplicate_successor() {
    let dir = std::env::temp_dir().join(format!("shenko-identity-{}", EntityId::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let agent = EntityId::new();
    {
        let store = Store::open(dir.join("s.db"), dir.join("cas")).unwrap();
        assert_eq!(
            store
                .initialize_identity(&DefaultIdentityPolicy::genesis(agent, Some("小满")))
                .unwrap()
                .revision,
            1
        );
        // 再次 ensure 不覆盖已有身份。
        assert_eq!(
            store
                .initialize_identity(&DefaultIdentityPolicy::genesis(agent, Some("别的")))
                .unwrap()
                .display_name
                .as_deref(),
            Some("小满")
        );
        let current = store.latest_identity(agent).unwrap().unwrap();
        let next = DefaultIdentityPolicy::successor(
            &current,
            &IdentityChange::Soul("慢一点，想清楚。".into()),
            IdentitySource::Operator,
        )
        .unwrap();
        store.append_identity(&next, current.revision).unwrap();
    }
    let store = Store::open(dir.join("s.db"), dir.join("cas")).unwrap();
    let current = store.latest_identity(agent).unwrap().unwrap();
    assert_eq!(
        (current.revision, current.display_name.as_deref()),
        (2, Some("小满"))
    );
    assert_eq!(current.naming, NamingOrigin::UserGiven);

    // 两个编辑者基于同一 revision 2 产生的后继：只有一个能落盘。
    let a = DefaultIdentityPolicy::successor(
        &current,
        &IdentityChange::Name("岚".into()),
        IdentitySource::Operator,
    )
    .unwrap();
    let b = DefaultIdentityPolicy::successor(
        &current,
        &IdentityChange::Name("竞争者".into()),
        IdentitySource::Operator,
    )
    .unwrap();
    store.append_identity(&a, current.revision).unwrap();
    assert!(
        store
            .append_identity(&b, current.revision)
            .unwrap_err()
            .to_string()
            .contains("IDENTITY_REVISION_CONFLICT")
    );
    let history = store.identity_history(agent).unwrap();
    assert_eq!(
        history.iter().map(|p| p.revision).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert!(history.iter().all(|p| p.agent_id == agent));
    assert_eq!(history[2].display_name.as_deref(), Some("岚"));
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn identity_legacy_rows_deserialize_and_provenance_restore_roundtrips() {
    use shenko_types::identity::{IdentityProfile, IdentityProvenance};

    let dir = std::env::temp_dir().join(format!("shenko-identity-compat-{}", EntityId::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("s.db");
    let agent = EntityId::new();
    let store = Store::open(db_path.clone(), dir.join("cas")).unwrap();

    // Insert a legacy JSON row written before `provenance` existed (zero schema bump).
    let legacy_json = serde_json::json!({
        "agent_id": agent,
        "revision": 1,
        "display_name": "旧版小满",
        "naming": "user_given",
        "soul": "先看清事实。",
        "personality": "平静直白",
        "source": { "kind": "genesis" },
        "created_at": "2026-12-20T00:00:00Z"
    })
    .to_string();
    drop(store);
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO identity_profiles (agent_id, revision, profile, created_at) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![agent.to_string(), 1_i64, legacy_json, "2026-12-20T00:00:00Z"],
        )
        .unwrap();
    }

    let store = Store::open(db_path, dir.join("cas")).unwrap();
    let r1: IdentityProfile = store.latest_identity(agent).unwrap().unwrap();
    assert_eq!(r1.revision, 1);
    assert_eq!(r1.display_name.as_deref(), Some("旧版小满"));
    assert_eq!(r1.soul.as_deref(), Some("先看清事实。"));
    assert_eq!(r1.provenance, None);

    // Revision 2 with factual trigger provenance (never blocking).
    let mut r2 = DefaultIdentityPolicy::successor(
        &r1,
        &IdentityChange::Soul("临时漂移的句子".into()),
        IdentitySource::Subject {
            step_id: EntityId::new(),
            step_no: 4,
        },
    )
    .unwrap();
    r2.provenance = Some(IdentityProvenance {
        trigger_channels: vec!["qq:group".into()],
        trigger_event_ids: vec![EntityId::new()],
        restored_from_revision: None,
    });
    store.append_identity(&r2, 1).unwrap();

    // Revision 3 restores revision 1 monotonically (K3 immutable history preserved).
    let target = store.identity_at_revision(agent, 1).unwrap().unwrap();
    let r3 = DefaultIdentityPolicy::restore_to(
        &r2,
        &target,
        IdentitySource::Subject {
            step_id: EntityId::new(),
            step_no: 5,
        },
        Some(IdentityProvenance {
            trigger_channels: vec!["web".into()],
            trigger_event_ids: vec![],
            restored_from_revision: None,
        }),
    )
    .unwrap();
    store.append_identity(&r3, 2).unwrap();

    let latest = store.latest_identity(agent).unwrap().unwrap();
    assert_eq!(latest.revision, 3);
    assert_eq!(latest.soul.as_deref(), Some("先看清事实。"));
    assert_eq!(
        latest.provenance.as_ref().and_then(|p| p.restored_from_revision),
        Some(1)
    );
    assert_eq!(store.identity_history(agent).unwrap().len(), 3);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}
