//! Regression: optional tail/anchor retention and pointer hygiene suffixes
//! must not make budget-compact exceed its offered room when its mandatory
//! window would fit, nor may shedding touch must-keep units or limits.
use std::sync::Arc;

use shenko_compact_budget::{BudgetCompact, BudgetConfig};
use shenko_context_policy::{
    CallStatus, HistorySource, ItemKind, MemoryHistory, ModelCaps, PolicyRegistry, WindowEntry, estimate_tokens,
};
use shenko_types::ids::EntityId;

fn pointer_heavy_history() -> MemoryHistory {
    let history = MemoryHistory::new();
    history.append(ItemKind::System, "system prompt", 50);
    history.append(
        ItemKind::ToolCall {
            call_id: "pending-must-keep".into(),
            tool: "ssh".into(),
            args_ref: "ledger://call/pending-must-keep".into(),
            status: CallStatus::Pending,
        },
        "ssh host deploy",
        300,
    );
    for conversation in 0..8 {
        let conv = Some(format!("conv-{conversation}"));
        for unit in 0..4 {
            let args = format!(
                "{{\"audience\":\"group\",\"id\":\"12345{conversation}\",\"text\":\"{}\"}}",
                "预览消息内容".repeat(12)
            );
            history.append_in_conversation(
                ItemKind::ToolCall {
                    call_id: EntityId::new().to_string(),
                    tool: format!("send_notice_{conversation}"),
                    args_ref: "ref".into(),
                    status: CallStatus::Executed { ok: true },
                },
                &args,
                estimate_tokens(&args),
                conv.clone(),
            );
            history.append_in_conversation(
                ItemKind::ToolCall {
                    call_id: EntityId::new().to_string(),
                    tool: "exec_shell".into(),
                    args_ref: "ref".into(),
                    status: CallStatus::Unknown,
                },
                "unknown call",
                4,
                conv.clone(),
            );
            history.append_in_conversation(
                ItemKind::User,
                format!("chat {conversation} {unit} {}", "聊".repeat(40)),
                45,
                conv.clone(),
            );
        }
    }
    for n in 0..80 {
        history.append_in_conversation(
            ItemKind::User,
            format!("recent {n} {}", "近".repeat(80)),
            90,
            Some("conv-recent".into()),
        );
    }
    history
}

#[test]
fn pointer_splits_do_not_refuse_a_window_that_fits_real_room() {
    let history = pointer_heavy_history();
    let used: u32 = history.snapshot().iter().map(|item| item.tokens).sum();
    let room = ModelCaps { model_id: "m".into(), max_context: 2_500, vision: None };
    let registry = PolicyRegistry::new();
    registry.install(Arc::new(BudgetCompact::new(BudgetConfig::default()))).unwrap();

    // Round 1: offered capacity equals real room.
    let (window, _) = registry.prepare(&history, &room, used)
        .expect("a fitting mandatory window exists well below room 2500");
    assert!(window.cost.window_tokens <= room.max_context, "window {} > room {}", window.cost.window_tokens, room.max_context);
    assert!(window.cost.window_tokens < used);
    assert!(window.carried_calls.contains(&"pending-must-keep".to_string()));
    let verbatim_pending = window.entries.iter().any(|entry| {
        matches!(entry, WindowEntry::Verbatim { at, .. }
            if history.read_range(at.seq, at.seq).unwrap().iter().any(|item| {
                matches!(&item.kind, ItemKind::ToolCall { call_id, .. } if call_id == "pending-must-keep")
            }))
    });
    assert!(verbatim_pending, "pending tool call unit stays verbatim");

    // Additional-round tightened target below room still fits real room via registry fallback.
    let target = ModelCaps { model_id: "m".into(), max_context: 1_600, vision: None };
    let candidate = registry.prepare_candidate_with_target(&history, &room, used, &target)
        .expect("tightened target falls back to a candidate within real room");
    assert!(candidate.window.cost.window_tokens <= room.max_context);

    // Starved room below the mandatory Pending call must still refuse (limits never relaxed).
    let starved = ModelCaps { model_id: "m".into(), max_context: 350, vision: None };
    assert!(registry.prepare(&history, &starved, used).is_err(), "starved room still refuses cleanly");
}

#[test]
fn real_rooms_1861_and_46_respect_capacity() {
    let history = pointer_heavy_history();
    let used: u32 = history.snapshot().iter().map(|item| item.tokens).sum();
    let registry = PolicyRegistry::new();
    registry.install(Arc::new(BudgetCompact::new(BudgetConfig::default()))).unwrap();

    // Observed real history room: admitted_input 148_265 - immutable 146_404 = 1_861.
    let real_room = 148_265u32 - 146_404u32;
    assert_eq!(real_room, 1_861);
    let caps_a = ModelCaps { model_id: "m".into(), max_context: real_room, vision: None };
    let (window, _) = registry.prepare(&history, &caps_a, used)
        .expect("room 1861 must fit once optional pointer splits are bounded");
    assert!(window.cost.window_tokens <= real_room);
    assert_eq!(window.cost.frames, 0);
    assert!(window.derivatives.is_empty(), "budget-compact window is frame-less");
    assert!(window.carried_calls.contains(&"pending-must-keep".to_string()));

    // Observed starved room: 148_159 - 148_113 = 46; refusal depends only on room.
    let room_b = 148_159u32 - 148_113u32;
    assert_eq!(room_b, 46);
    for max_context in [room_b, 147_900u32 - 147_854u32] {
        let starved = ModelCaps { model_id: "m".into(), max_context, vision: None };
        assert!(registry.prepare(&history, &starved, used).is_err(), "room 46 must refuse cleanly");
    }
}
