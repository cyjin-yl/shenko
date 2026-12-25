//! Budget compact through the real pinned Cordis runtime: install, window
//! commit, replacement fencing and raw-history recovery after uninstall.
use std::sync::Arc;

use shenko_compact_budget::{BudgetCompactPlugin, BudgetConfig, POLICY_ID};
use shenko_context_policy::{
    CallStatus, CommitError, ContextPolicyHost, HistorySource, ItemKind, MemoryHistory, ModelCaps,
    PolicyError, PolicyRegistry, WindowEntry,
};
use shenko_kernel::PluginRegistry;
use tokio_util::sync::CancellationToken;

fn caps() -> ModelCaps {
    ModelCaps { model_id: "text-only".into(), max_context: 4000, vision: None }
}

#[tokio::test(flavor = "multi_thread")]
async fn budget_window_keeps_unfinished_calls_and_fences_replaced_generations() {
    let history = MemoryHistory::new();
    history.append(ItemKind::System, "system prompt", 100);
    // A large old call still Pending in the execution ledger (review numbers:
    // max 4000, system 100, call 2300): the first window stays above trigger.
    history.append(
        ItemKind::ToolCall {
            call_id: "ssh-1".into(),
            tool: "ssh".into(),
            args_ref: "ledger://call/ssh-1".into(),
            status: CallStatus::Pending,
        },
        "ssh host deploy",
        2300,
    );
    for n in 0..30 {
        history.append(ItemKind::User, format!("question {n}"), 60);
        history.append(ItemKind::Assistant { cancelled: false }, format!("answer {n}"), 60);
    }
    let used: u32 = history.snapshot().iter().map(|i| i.tokens).sum();

    let host = PluginRegistry::new(CancellationToken::new());
    let registry = Arc::new(PolicyRegistry::new());
    host.spawn(ContextPolicyHost, registry.clone()).await.unwrap();
    let budget = host.spawn(BudgetCompactPlugin, BudgetConfig::default()).await.unwrap();
    assert_eq!(registry.installed()[0].0.id, POLICY_ID);
    assert!(registry.should_compact(&caps(), used));

    let (prepared, _) = registry.prepare(&history, &caps(), used).unwrap();
    assert_eq!(prepared.carried_calls, vec!["ssh-1".to_string()]);
    assert!(prepared.cost.window_tokens < prepared.cost.source_tokens);
    assert_eq!(prepared.cost.model_calls, 0);

    // Replacing the plugin generation invalidates the window it prepared.
    host.restart(&budget).await.unwrap();
    let stale = registry.commit(prepared, &history).unwrap_err();
    assert!(matches!(stale, CommitError::StalePolicy { .. }));

    // In-place update on the same Fiber: the new config is validated like an
    // install (an invalid one never reaches Cordis) and installs a new epoch.
    let invalid = BudgetConfig { trigger_ratio: 0.0, ..BudgetConfig::default() };
    assert!(BudgetCompactPlugin::update(invalid).is_err());
    let before = registry.installed()[0].1;
    let tighter = BudgetConfig { trigger_ratio: 0.8, ..BudgetConfig::default() };
    budget.update(BudgetCompactPlugin::update(tighter).unwrap()).await.unwrap();
    let after = registry.installed();
    assert_eq!(after.len(), 1, "the old generation's cleanup removed only itself");
    assert!(after[0].1 > before);

    let (prepared, _) = registry.prepare(&history, &caps(), used).unwrap();
    // A message arriving between prepare and commit is carried, not lost.
    let late = history.append(ItemKind::User, "late message", 10);
    let window = registry.commit(prepared, &history).unwrap();
    assert_eq!(window.policy_id.as_deref(), Some(POLICY_ID));
    // System prompt + the carried call are an identical prefix; the rest is recomputed.
    assert_eq!(window.cost.reusable_prefix_tokens, 2400);

    // Still above the trigger, but re-cutting the same raw history gains
    // nothing against the window the model sees now: refused, not repeated.
    let now: u32 = window.materialize(&history).unwrap().iter().map(WindowEntry::tokens).sum();
    assert!(registry.should_compact(&caps(), now));
    let again = registry.prepare(&history, &caps(), now).unwrap_err();
    assert_eq!(again.attempts()[0].outcome, Err(PolicyError::NoReduction));

    // Uninstall the strategy; the committed window still resolves to raw events.
    budget.dispose().await.unwrap();
    assert!(registry.installed().is_empty());
    let visible = registry.ledger().current().unwrap().materialize(&history).unwrap();
    assert!(visible.iter().any(|e| matches!(e, WindowEntry::Verbatim { at, .. } if *at == late)));
    let pending_call = visible.iter().find_map(|e| match e {
        WindowEntry::Verbatim { at, .. } => history.read_event(at.event_id).unwrap().filter(|i| {
            matches!(i.kind, ItemKind::ToolCall { status: CallStatus::Pending, .. })
        }),
        _ => None,
    });
    assert!(pending_call.is_some(), "actively pending call stays whole and keeps its status");
    let (from, to) = visible
        .iter()
        .find_map(|e| match e {
            WindowEntry::Pointer { from, to, .. } => Some((*from, *to)),
            _ => None,
        })
        .unwrap();
    assert_eq!(history.read_range(from, to).unwrap().len() as u64, to - from + 1);
    host.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_and_acknowledged_unknown_compact_to_pointers_and_pending_inside_resolved_delegation_does_not_pin_chat() {
    use shenko_compact_budget::BudgetCompact;
    use shenko_context_policy::{Projected, WindowLedger};

    let history = MemoryHistory::new();
    history.append(ItemKind::System, "system prompt", 100);
    // Large unacknowledged Unknown call (would previously exceed budget forever).
    history.append(
        ItemKind::ToolCall {
            call_id: "qq-unknown-1".into(),
            tool: "send_channel_message".into(),
            args_ref: "ledger://call/qq-unknown-1".into(),
            status: CallStatus::Unknown,
        },
        "huge unknown payload",
        3000,
    );
    // Explicitly acknowledged unknown call (X11).
    history.append(
        ItemKind::ToolCall {
            call_id: "napcat-ack-1".into(),
            tool: "send_group_msg".into(),
            args_ref: "ledger://call/napcat-ack-1".into(),
            status: CallStatus::AcknowledgedUnknown,
        },
        "huge acknowledged unknown payload",
        3000,
    );
    // Long resolved async delegation wrapping 20 turns of ordinary chat AND one small Pending call.
    history.append(
        ItemKind::ToolCall {
            call_id: "async-deleg-1".into(),
            tool: "delegate".into(),
            args_ref: "ledger://call/async-deleg-1".into(),
            status: CallStatus::Executed { ok: true },
        },
        "long async delegation start",
        100,
    );
    for n in 0..10 {
        history.append(ItemKind::User, format!("interleaved before {n}"), 200);
        history.append(ItemKind::Assistant { cancelled: false }, format!("reply before {n}"), 200);
    }
    let pending_ref = history.append(
        ItemKind::ToolCall {
            call_id: "tiny-pending".into(),
            tool: "send_msg".into(),
            args_ref: "ledger://call/tiny-pending".into(),
            status: CallStatus::Pending,
        },
        "tiny active call",
        40,
    );
    for n in 0..10 {
        history.append(ItemKind::User, format!("interleaved after {n}"), 200);
        history.append(ItemKind::Assistant { cancelled: false }, format!("reply after {n}"), 200);
    }
    history.append(
        ItemKind::ToolResult {
            call_id: "async-deleg-1".into(),
            status: CallStatus::Executed { ok: true },
        },
        "long async delegation done",
        100,
    );
    for n in 0..4 {
        history.append(ItemKind::User, format!("recent question {n}"), 60);
        history.append(ItemKind::Assistant { cancelled: false }, format!("recent answer {n}"), 60);
    }

    let used: u32 = history.snapshot().iter().map(|i| i.tokens).sum();
    let tight_caps = ModelCaps { model_id: "text-only".into(), max_context: 2000, vision: None };
    let registry = PolicyRegistry::new();
    registry.install(Arc::new(BudgetCompact::new(BudgetConfig::default()))).unwrap();

    let (prepared, _) = registry.prepare(&history, &tight_caps, used).unwrap();
    // Only the actively Pending call is carried verbatim as mandatory; Unknown and
    // AcknowledgedUnknown compacted cleanly and the resolved delegation did NOT lock chat.
    assert_eq!(prepared.carried_calls, vec!["tiny-pending".to_string()]);
    assert!(prepared.cost.window_tokens < 1500, "window compacted far below source: {}", prepared.cost.window_tokens);

    let unknown_pointer = prepared.entries.iter().find_map(|entry| match entry {
        WindowEntry::Pointer { note, .. } if note.contains("qq-unknown-1") => Some(note.as_str()),
        _ => None,
    }).expect("Unknown call must be compacted into a recoverable pointer");
    assert!(unknown_pointer.contains("seq=1"), "{unknown_pointer}");
    assert!(unknown_pointer.contains("status=Unknown"), "{unknown_pointer}");
    assert!(unknown_pointer.contains("reconciliation"), "{unknown_pointer}");
    assert!(!unknown_pointer.contains("napcat-ack-1"), "AcknowledgedUnknown does not emit an unacknowledged suffix");

    let window = registry.commit(prepared, &history).unwrap();
    assert_eq!(window.cost.open_calls, 1, "only the active Pending call counts as open");
    // Unchanged Unknown and AcknowledgedUnknown stay compacted (no forced rehydration).
    let projected = WindowLedger::default().project(&window, &history).unwrap();
    assert!(projected.iter().any(|p| matches!(p, Projected::Event(item) if item.at == pending_ref)));
    assert!(!projected.iter().any(|p| matches!(p,
        Projected::Event(item) if matches!(&item.kind,
            ItemKind::ToolCall { call_id, .. } if call_id == "qq-unknown-1" || call_id == "napcat-ack-1"))));
    assert!(projected.iter().any(|p| matches!(p, Projected::Note { text, .. } if text.contains("qq-unknown-1"))));
}

#[test]
fn budget_compact_preserves_displaced_conversation_anchors_and_handoff_digest() {
    use shenko_compact_budget::BudgetCompact;

    let history = MemoryHistory::new();
    history.append(ItemKind::System, "system prompt", 80);

    let conv_a = Some("send_chan_1_aaa:group:alpha".to_string());
    let conv_b = Some("send_chan_1_aaa:group:beta".to_string());
    let conv_c = Some("send_chan_1_aaa:group:gamma".to_string());

    // Early exchange in group:alpha + committed remember entry.
    let alpha_q = history.append_in_conversation(
        ItemKind::User,
        "请给我写一份缓存一致性分析报告",
        40,
        conv_a.clone(),
    );
    let alpha_reply = history.append_in_conversation(
        ItemKind::ToolCall {
            call_id: "send-alpha-1".into(),
            tool: "send_chan_1_aaa".into(),
            args_ref: "ledger://call/send-alpha-1".into(),
            status: CallStatus::Executed { ok: true },
        },
        r#"{"audience":"group","id":"alpha","text":"缓存一致性分析报告正文：三种协议对比..."}"#,
        45,
        conv_a.clone(),
    );
    history.append(
        ItemKind::ToolCall {
            call_id: "mem-1".into(),
            tool: "remember".into(),
            args_ref: "ledger://call/mem-1".into(),
            status: CallStatus::Executed { ok: true },
        },
        r#"{"text":"已完成缓存一致性分析报告并发送至群 alpha","knowledge_kind":"note"}"#,
        35,
    );

    // Noisy burst across two other groups pushes group:alpha well before tail_start.
    for i in 0..24 {
        let conv = if i % 2 == 0 { conv_b.clone() } else { conv_c.clone() };
        history.append_in_conversation(
            ItemKind::User,
            format!("noisy chatter turn {i} {}", "x".repeat(400)),
            140,
            conv.clone(),
        );
        history.append_in_conversation(
            ItemKind::Assistant { cancelled: false },
            format!("reply chatter {i} {}", "y".repeat(400)),
            140,
            conv,
        );
    }

    let used: u32 = history.snapshot().iter().map(|i| i.tokens).sum();
    let caps = ModelCaps { model_id: "text-only".into(), max_context: 4000, vision: None };
    let registry = PolicyRegistry::new();
    registry.install(Arc::new(BudgetCompact::new(BudgetConfig::default()))).unwrap();

    let (prepared, _) = registry.prepare(&history, &caps, used).unwrap();
    // Displaced conversation alpha keeps its recent anchor units verbatim.
    let kept: Vec<u64> = prepared
        .entries
        .iter()
        .filter_map(|e| match e {
            WindowEntry::Verbatim { at, .. } => Some(at.seq),
            _ => None,
        })
        .collect();
    assert!(
        kept.contains(&alpha_q.seq) && kept.contains(&alpha_reply.seq),
        "displaced conversation anchor units should stay verbatim: kept={kept:?}"
    );
    // Dropped pointer includes a structured handoff digest referencing the remember entry.
    let digests: Vec<&str> = prepared
        .entries
        .iter()
        .filter_map(|e| match e {
            WindowEntry::Pointer { note, .. } => Some(note.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        digests.iter().any(|note| note.contains("compacted handoff digest") && note.contains("缓存一致性分析报告")),
        "expected handoff digest with remember summary in pointers: {digests:?}"
    );

    // Disabling both features via config produces a bare pointer and drops alpha from verbatim.
    let disabled_cfg = BudgetCompact::config_from_json(&serde_json::json!({
        "trigger_ratio": 0.85,
        "recent_ratio": 0.3,
        "include_handoff_digest": false,
        "anchor_conversations": 0,
    }))
    .unwrap();
    registry.install(Arc::new(BudgetCompact::new(disabled_cfg))).unwrap();
    let (bare, _) = registry.prepare(&history, &caps, used).unwrap();
    assert!(
        !bare.entries.iter().any(|e| matches!(e, WindowEntry::Verbatim { at, .. } if at.seq == alpha_q.seq)),
        "disabling anchor_conversations must drop displaced conversation from verbatim"
    );
    assert!(
        !bare.entries.iter().any(|e| matches!(e, WindowEntry::Pointer { note, .. } if note.contains("compacted handoff digest"))),
        "disabling include_handoff_digest must omit handoff digest"
    );
}
