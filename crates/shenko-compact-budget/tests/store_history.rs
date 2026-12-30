//! Budget compact over committed SQLite session events and a SQLite window
//! chain: after the store is closed and reopened, the committed window is the
//! head and still resolves to every raw event, without plugin or registry.
use std::sync::Arc;

use shenko_compact_budget::{BudgetCompact, BudgetConfig};
use shenko_context_policy::{
    CallStatus, HistorySource, ItemKind, ModelCaps, PolicyRegistry, Projected, StoreHistory, StoreWindowLog,
    TokenCounter, WindowEntry, WindowLedger,
};
use shenko_store::Store;
use shenko_types::ids::EntityId;
use shenko_types::store::{RawSessionEvent, WriteBatch};

#[test]
fn window_over_store_survives_reopen_and_keeps_every_raw_event() {
    let dir = std::env::temp_dir().join(format!("shenko-c20-{}", EntityId::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let (db, cas) = (dir.join("shenko.db"), dir.join("cas"));
    let session = EntityId::new();
    let count: TokenCounter = Arc::new(|text: &str| 20 + text.len() as u32);

    let store = Arc::new(Store::open(db.clone(), cas.clone()).unwrap());
    // No WriteBatch path creates raw_sessions yet (#6); stand in for that writer.
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT INTO raw_sessions (session_id, agent_id, started_at, data) VALUES (?1, ?2, '0', '{}')",
            [session.to_string(), EntityId::new().to_string()],
        )
        .unwrap();
    let mut events = vec![
        ("system", r#"{"text":"system prompt"}"#.to_string()),
        // Payload claims success without an operation link: must remain Unknown.
        ("tool_call", r#"{"text":"ssh host deploy","call_id":"ssh-1","tool":"ssh","args_ref":"ledger://call/ssh-1","status":{"Executed":{"ok":true}}}"#.into()),
        ("napcat_image", r#"{"text":"[image 1.png]"}"#.into()),
        ("tool_result", r#"{"text":"result without call id"}"#.into()),
        ("user", "plain text, not JSON".into()),
    ];
    for n in 0..30 {
        events.push(("user", serde_json::json!({ "text": format!("question {n}") }).to_string()));
        events.push(("assistant", serde_json::json!({ "text": format!("answer {n}") }).to_string()));
    }
    // Claims success but names an operation the execution ledger does not
    // have: the ledger is authoritative, so this reads as Unknown.
    let claimed = serde_json::json!({
        "text": "git push", "call_id": "push-1", "operation_id": EntityId::new().to_string(),
        "status": { "Executed": { "ok": true } },
    });
    events.push(("tool_call", claimed.to_string()));
    // A payload version newer than the reader: kept raw, not reinterpreted.
    events.push(("user", r#"{"v":2,"parts":[{"kind":"text","value":"future"}]}"#.into()));
    let mut batch = WriteBatch::new();
    for (seq, (event_type, data)) in events.into_iter().enumerate() {
        batch.session_event_upserts.push(RawSessionEvent {
            event_id: EntityId::new(),
            session_id: session,
            seq: seq as i64,
            event_type: event_type.into(),
            role: event_type.into(),
            data,
        });
    }
    store.commit(batch).unwrap();

    let history = StoreHistory::new(store.clone(), session, count.clone());
    let raw = history.read_range(0, u64::MAX).unwrap();
    assert!(matches!(raw[1].kind, ItemKind::ToolCall { status: CallStatus::Unknown, .. }));
    assert_eq!(raw[2].kind, ItemKind::Other { event_type: "napcat_image".into(), role: "napcat_image".into() });
    assert_eq!(raw[3].kind, ItemKind::Other { event_type: "tool_result".into(), role: "tool_result".into() });
    assert_eq!((raw[4].kind.clone(), raw[4].text.as_str()), (ItemKind::User, "plain text, not JSON"));
    let n = raw.len();
    assert!(matches!(raw[n - 2].kind, ItemKind::ToolCall { status: CallStatus::Unknown, .. }));
    assert_eq!(raw[n - 1].kind, ItemKind::Other { event_type: "user@v2".into(), role: "user".into() });
    assert!(raw[n - 1].text.contains("future"));

    let caps = ModelCaps { model_id: "text-only".into(), max_context: 1000, vision: None };
    let log = Arc::new(StoreWindowLog::new(store.clone(), session));
    let registry = PolicyRegistry::with_ledger(WindowLedger::new(log));
    registry.install(Arc::new(BudgetCompact::new(BudgetConfig::default()))).unwrap();
    let used = raw.iter().map(|i| i.tokens).sum();
    let (prepared, _) = registry.prepare(&history, &caps, used).unwrap();
    let window = registry.commit(prepared, &history).unwrap();
    drop((registry, history, store));

    // Reopen: no plugin, no registry, only the store.
    let store = Arc::new(Store::open(db, cas).unwrap());
    let history = StoreHistory::new(store.clone(), session, count);
    let ledger = WindowLedger::new(Arc::new(StoreWindowLog::new(store, session)));
    let head = ledger.current().unwrap();
    assert_eq!(*head, window, "committed window is the durable head");
    let visible = head.materialize(&history).unwrap();
    // What the model would see: raw events resolved with kind and ledger
    // status intact, window notes kept apart from raw truth.
    let projected = ledger.project(&head, &history).unwrap();
    assert_eq!(projected.len(), visible.len());
    assert!(projected.iter().any(|p| matches!(p, Projected::Note { .. })));
    assert!(projected.iter().any(|p| matches!(p,
        Projected::Event(i) if matches!(i.kind, ItemKind::ToolCall { status: CallStatus::Unknown, .. }))));
    let mut seen = Vec::new();
    for entry in &visible {
        match entry {
            WindowEntry::Verbatim { at, .. } => {
                assert_eq!(history.read_event(at.event_id).unwrap().unwrap().at, *at);
                seen.push(at.seq);
            }
            WindowEntry::Pointer { from, to, .. } => {
                seen.extend(history.read_range(*from, *to).unwrap().iter().map(|i| i.at.seq));
            }
            other => panic!("budget compact made a derived entry: {other:?}"),
        }
    }
    seen.sort_unstable();
    assert_eq!(seen, (0..raw.len() as u64).collect::<Vec<_>>(), "every raw event addressable");
    let _ = std::fs::remove_dir_all(dir);
}

/// The window materialization path (`project` -> `read_events`) resolves
/// every verbatim event's recorded step in one batch. Before the fix each
/// assistant event issued its own point read
/// (`SELECT data FROM subject_steps WHERE step_id=?1 AND branch_id=?2`) plus a
/// point history read; now the whole set loads through one
/// `step_id IN (SELECT ...)` query. This is the batch path the
/// `adopt_prepared` request stage uses to project a committed window.
#[test]
fn adopt_prepared_batches_model_step_reads() {
    let dir = std::env::temp_dir().join(format!("shenko-c20-adopt-{}", EntityId::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let (db, cas) = (dir.join("shenko.db"), dir.join("cas"));
    let session = EntityId::new();
    let count: TokenCounter = Arc::new(|text: &str| 20 + text.len() as u32);
    let store = Arc::new(Store::open(db.clone(), cas.clone()).unwrap());
    let ledger_id = store.ledger.ledger_id();
    // No WriteBatch path creates raw_sessions yet; stand in for that writer.
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT INTO raw_sessions (session_id, agent_id, started_at, data) VALUES (?1, ?2, '0', '{}')",
            rusqlite::params![session.to_string(), session.to_string()],
        )
        .unwrap();

    // Eight committed model steps, each with a sealed result and outcome
    // object bound to the assistant fact below.
    let mut assistant_ids = Vec::new();
    let mut assistant_data = Vec::new();
    for index in 0..8u64 {
        let step_id = EntityId::new();
        let request_id = EntityId::new();
        let text = format!("answer {index}");
        let result = store
            .cas
            .seal_object(text.as_bytes(), "text/plain", "fixture", "raw", 1)
            .unwrap()
            .object;
        let outcome = store
            .cas
            .seal_object(
                serde_json::to_vec(&serde_json::json!({
                    "schema_version": 2,
                    "tool_calls": [],
                    "request_id": request_id,
                    "result_ref": result,
                    "stop_reason": "end_turn",
                    "raw_response": "{\"fixture\":true,\"stop_reason\":\"end_turn\"}",
                    "usage": null,
                }))
                .unwrap()
                .as_slice(),
                "application/json",
                "model_outcomes",
                "SubjectModelOutcome",
                2,
            )
            .unwrap()
            .object;
        let step = shenko_types::subject::SubjectStep {
            step_id,
            branch_id: shenko_types::ids::BranchId(session.0),
            step_no: index + 1,
            expected_parent_commit: shenko_types::commit::CommitRef::new(
                ledger_id,
                shenko_types::ids::LedgerSeq::ZERO,
            ),
            controller_epoch: shenko_types::ids::ControllerEpoch(0),
            software_generation: shenko_types::ids::RuntimeGeneration("fixture".to_owned()),
            state: shenko_types::subject::SubjectStepState::Committed,
            input_plan_ref: None,
            context_revision: None,
            active_request_id: Some(request_id),
            active_attempt_id: None,
            model_result_ref: Some(result.clone()),
            model_outcome_ref: Some(outcome.clone()),
            decision_ref: None,
            commit_ref: None,
            retry_reason_ref: None,
            record_revision: shenko_types::ids::RecordRevision(0),
            created_by_step_id: None,
        };
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute(
                "INSERT INTO subject_steps (step_id, branch_id, step_no, state, data, updated_commit_seq) VALUES (?1, ?2, ?3, 'committed', ?4, ?3)",
                rusqlite::params![
                    step_id.to_string(),
                    session.to_string(),
                    index as i64 + 1,
                    serde_json::to_string(&step).unwrap()
                ],
            )
            .unwrap();
        assistant_ids.push(EntityId::new());
        assistant_data.push(serde_json::json!({
            "v": 1,
            "text": text,
            "step_id": step_id.to_string(),
            "request_id": request_id.to_string(),
            "model_result_ref": result,
            "model_outcome_ref": outcome,
        }));
    }

    // A committed raw history: user events first, then the eight assistant
    // facts last so they fall inside the recent tail BudgetCompact keeps.
    let mut batch = WriteBatch::new();
    let mut seq = 0i64;
    for index in 0..40 {
        batch.session_event_upserts.push(RawSessionEvent {
            event_id: EntityId::new(),
            session_id: session,
            seq,
            event_type: "user".into(),
            role: "user".into(),
            data: serde_json::json!({"v": 1, "text": format!("question {index}")}).to_string(),
        });
        seq += 1;
    }
    for (index, event_id) in assistant_ids.iter().enumerate() {
        batch.session_event_upserts.push(RawSessionEvent {
            event_id: *event_id,
            session_id: session,
            seq,
            event_type: "assistant".into(),
            role: "assistant".into(),
            data: serde_json::to_string(&assistant_data[index]).unwrap(),
        });
        seq += 1;
    }
    store.commit(batch).unwrap();

    let history = StoreHistory::new(store.clone(), session, count).with_native_reasoning(true);
    // The window is already over half the limit so BudgetCompact must reduce it.
    let used: u32 = history.read_range(0, u64::MAX).unwrap().iter().map(|item| item.tokens).sum();
    let caps = ModelCaps { model_id: "text-only".into(), max_context: 1000, vision: None };
    let ledger = WindowLedger::new(Arc::new(StoreWindowLog::new(store.clone(), session)));
    let registry = PolicyRegistry::with_ledger(WindowLedger::new(Arc::new(StoreWindowLog::new(
        store.clone(),
        session,
    ))));
    registry
        .install(Arc::new(BudgetCompact::new(BudgetConfig::default())))
        .unwrap();
    let candidate = registry
        .prepare_candidate(&history, &caps, used)
        .expect("the committed window prepares");
    registry.publish(candidate).expect("the candidate publishes");
    let (window, _attempts) = shenko_store::test_support::with_sqlite_work_observation(&store, || {
        registry.adopt_prepared(&history)
    })
    .0
    .expect("adopt over the store-backed window succeeds")
    .expect("a prepared candidate is adopted");
    assert_eq!(window.generation, 1, "the committed window adopts once");

    // Projecting the committed window resolves every verbatim event through
    // the batch history read: one subject_steps batch, no per-event point
    // step or point history read.
    let (projected, work) = shenko_store::test_support::with_sqlite_work_observation(&store, || {
        ledger.project(&window, &history)
    });
    let projected = projected.expect("the window projects");
    assert!(!projected.is_empty(), "the window projects its verbatim events");
    let sqls: Vec<&str> = work.iter().map(|work| work.sql.as_str()).collect();
    let step_reads = sqls
        .iter()
        .filter(|sql| sql.contains("FROM subject_steps") && sql.contains("json_each"))
        .count();
    let point_step = sqls
        .iter()
        .filter(|sql| sql.contains("FROM subject_steps WHERE step_id=?1"))
        .count();
    let point_history = sqls
        .iter()
        .filter(|sql| sql.contains("FROM session_events WHERE event_id=?1"))
        .count();
    assert!(step_reads >= 1, "window steps load in one batch: {sqls:#?}");
    assert_eq!(point_step, 0, "no per-event point step read: {sqls:#?}");
    assert_eq!(point_history, 0, "no per-event point history read: {sqls:#?}");
    let _ = std::fs::remove_dir_all(dir);
}
