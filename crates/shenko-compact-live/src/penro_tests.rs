// SPDX-License-Identifier: MIT OR Apache-2.0
//! `penro-compact` 适配层的单元与端到端测试。
use crate::penro::{PenroCompactConfig, PenroCompactPolicy, excerpt, structure_view};
use serde_json::json;
use shenko_context_policy::PolicyRegistry;
use shenko_context_policy::{
    CallStatus, ContextInput, ContextPolicy, HistoryItem, ItemKind, MemoryHistory, ModelCaps,
    PolicyError, PreparedWindow, TriggerInput, WindowBase, WindowEntry, with_preparation_stop,
};
use shenko_types::ids::EntityId;
use std::sync::Arc;

const OK: CallStatus = CallStatus::Executed { ok: true };

fn call(id: &str, tool: &str) -> ItemKind {
    ItemKind::ToolCall {
        call_id: id.into(),
        tool: tool.into(),
        args_ref: id.into(),
        status: OK,
    }
}

fn result(id: &str) -> ItemKind {
    ItemKind::ToolResult {
        call_id: id.into(),
        status: OK,
    }
}

fn pending(id: &str, tool: &str) -> ItemKind {
    ItemKind::ToolCall {
        call_id: id.into(),
        tool: tool.into(),
        args_ref: id.into(),
        status: CallStatus::Pending,
    }
}

fn caps(max_context: u32) -> ModelCaps {
    ModelCaps {
        model_id: "test".into(),
        max_context,
        vision: None,
    }
}

fn prepare(
    policy: &PenroCompactPolicy,
    items: &[HistoryItem],
    caps: &ModelCaps,
    used: u32,
) -> Result<PreparedWindow, PolicyError> {
    policy.prepare(&ContextInput {
        base: WindowBase {
            source_window: EntityId::nil(),
            leaf_seq: items.last().map_or(0, |item| item.at.seq),
            model_generation: 0,
            policy_epoch: 1,
        },
        items, prior_entries: &[],
        reserved: caps,
        caps,
        used_tokens: used,
        rollover: false,
    })
}

/// 系统前缀、四轮已完成的工具往返、最后一个用户轮，以及其后的尾部与一次未完成调用。
fn history() -> Vec<HistoryItem> {
    let h = MemoryHistory::new();
    h.append(ItemKind::System, "system", 20);
    for round in 0..4 {
        let id = format!("c{round}");
        h.append(call(&id, "workspace.read"), "{\"path\":\"/tmp/data\"}", 12);
        h.append(
            result(&id),
            format!("line {round}\n{}", "payload ".repeat(200)),
            3000,
        );
        h.append(
            ItemKind::Assistant { cancelled: false },
            format!("第 {round} 轮：已核对输出。"),
            40,
        );
    }
    h.append(ItemKind::User, "继续", 8);
    h.append(
        call("tail", "workspace.read"),
        "{\"path\":\"/tmp/tail\"}",
        12,
    );
    h.append(result("tail"), "tail body", 900);
    h.append(pending("open", "bash"), "{}", 12);
    h.snapshot()
}

#[test]
fn the_default_configuration_is_valid_and_malformed_documents_are_refused() {
    let default = PenroCompactPolicy::config_from_json(&json!({})).expect("空文档采用默认值");
    assert_eq!(default.digest_max_chars, 1200);
    assert!(PenroCompactPolicy::config_from_json(&json!({"preset": "paper-v1"})).is_ok());
    assert!(PenroCompactPolicy::config_from_json(&json!({"rates": [10.0, 1.0, 50.0]})).is_ok());
    assert!(PenroCompactPolicy::config_from_json(&json!([])).is_err());
    assert!(PenroCompactPolicy::config_from_json(&json!({"trigger_ratio": 2})).is_err());
    assert!(PenroCompactPolicy::config_from_json(&json!({"trigger_ratio": 0})).is_err());
    // 缓存读取价高于输入价不是合法价卡。
    assert!(PenroCompactPolicy::config_from_json(&json!({"rates": [1.0, 2.0, 3.0]})).is_err());
    assert!(PenroCompactPolicy::config_from_json(&json!({"digest_max_chars": 10})).is_err());
    assert!(PenroCompactPolicy::config_from_json(&json!({"digest_max_chars": 40000})).is_err());
    assert!(PenroCompactPolicy::config_from_json(&json!({"lambda": 0})).is_err());
    assert!(
        PenroCompactPolicy::config_from_json(&json!({"lambda": 1, "conservatism": 2})).is_err()
    );
    assert!(PenroCompactPolicy::config_from_json(&json!({"preset": "unknown"})).is_err());
}

#[test]
fn feedback_is_once_per_committed_batch() -> Result<(), Box<dyn std::error::Error>> {
    the_archive_view_is_reversible()?;
    let registry = PolicyRegistry::new();
    let policy = Arc::new(PenroCompactPolicy::default());
    registry.install(policy.clone())?;
    let h = MemoryHistory::new();
    for id in ["a", "b"] {
        h.append(call(id, "workspace.read"), "{}", 10);
        h.append(result(id), r#"{ "key" : 1.00 }"#, 6000);
        h.append(ItemKind::User, "保留", 5);
    }
    let raw = h.snapshot();
    let caps = caps(20_000);
    let (candidate, _) = registry.prepare(&h, &caps, 19_000)?;
    assert_eq!(candidate, registry.prepare(&h, &caps, 19_000)?.0);
    assert_eq!(candidate.entries.len(), 4);
    let expected = {
        let state = policy.state.lock().unwrap();
        assert!(state.committed.is_none());
        let pending = state.pending.as_ref().unwrap();
        assert_eq!(pending.batch.plans.len(), 2);
        let mut controller = pending.session.controller.clone();
        controller.on_fold_committed(&pending.batch);
        controller
    };
    let committed = registry.commit(candidate.clone(), &h)?;
    assert!(registry.commit(candidate, &h).is_err());
    let state = policy.state.lock().unwrap();
    assert!(state.pending.is_none());
    let session = state.committed.as_ref().unwrap();
    assert_eq!(session.base.source_window, committed.id);
    assert_eq!(session.controller, expected);
    assert_eq!(h.snapshot(), raw);
    drop(state);

    // 折叠提交后，非紧急步骤仍须推进控制器的决策步并清除 just_compacted，
    // 同时对同一 base 的重试去重，使后续非紧急经济折叠不再被永久卡死。
    let nonurgent_caps = self::caps(40_000);
    let post = MemoryHistory::new();
    post.append(ItemKind::System, "system", 20);
    post.append(call("p1", "workspace.read"), "{}", 10);
    post.append(result("p1"), "economic payload ".repeat(120), 10_000);
    post.append(ItemKind::User, "继续观察", 5);
    let first_items = post.snapshot();
    let base_at = |items: &[HistoryItem]| WindowBase {
        source_window: committed.id,
        leaf_seq: items.last().map_or(0, |item| item.at.seq),
        model_generation: 0,
        policy_epoch: 1,
    };
    let step_prepare = |items: &[HistoryItem], used: u32| {
        policy.prepare(&ContextInput {
            base: base_at(items),
            items, prior_entries: &[],
            reserved: &nonurgent_caps,
            caps: &nonurgent_caps,
            used_tokens: used,
            rollover: false,
        })
    };
    assert_eq!(step_prepare(&first_items, 12_000), Err(PolicyError::NoReduction));
    let carry_after_first = policy
        .state
        .lock()
        .unwrap()
        .observed
        .as_ref()
        .expect("未折叠的决策步应保留进度")
        .after
        .get_carry_steps();
    assert_eq!(step_prepare(&first_items, 12_000), Err(PolicyError::NoReduction));
    assert_eq!(
        policy
            .state
            .lock()
            .unwrap()
            .observed
            .as_ref()
            .unwrap()
            .after
            .get_carry_steps(),
        carry_after_first,
        "同一决策步重试不得重复推进步长"
    );
    let mut nonurgent_folded = false;
    for step in 0..24 {
        post.append(
            ItemKind::Assistant { cancelled: false },
            format!("step {step}"),
            20,
        );
        post.append(ItemKind::User, format!("跟进 {step}"), 8);
        let items = post.snapshot();
        if let Ok(win) = step_prepare(&items, 12_000) {
            assert!(win.cost.window_tokens < win.cost.source_tokens);
            nonurgent_folded = true;
            break;
        }
    }
    assert!(
        nonurgent_folded,
        "提交一次折叠后，后续非紧急步骤应能清除 just_compacted 并触发经济折叠"
    );

    // 跨批次承接已提交折叠：历史中有超过 8 组被用户轮分隔的已完成工作时，
    // 第二次压缩必须承接前 8 组已提交摘要并继续折叠新批次，而非反复重选旧前缀被拒绝。
    let multi_registry = PolicyRegistry::new();
    let multi_policy = Arc::new(PenroCompactPolicy::default());
    multi_registry.install(multi_policy.clone())?;
    let multi_h = MemoryHistory::new();
    for i in 0..10 {
        let id = format!("b{i}");
        multi_h.append(call(&id, "workspace.read"), "{}", 10);
        multi_h.append(result(&id), format!("batch payload {i} ").repeat(90), 5_000);
        multi_h.append(ItemKind::User, format!("用户轮 {i}"), 5);
    }
    let multi_caps = self::caps(60_000);
    let (batch1, _) = multi_registry.prepare(&multi_h, &multi_caps, 55_000)?;
    let batch1_folds: Vec<_> = batch1
        .entries
        .iter()
        .filter(|e| matches!(e, WindowEntry::Text { .. }))
        .cloned()
        .collect();
    assert_eq!(batch1_folds.len(), 8, "第一批受 8 项单批上限约束");
    let committed1 = multi_registry.commit(batch1, &multi_h)?;
    // 模拟重启 / 替换策略实例 / 策略版本切换（清空内存中的 PenroState，使控制器重开，
    // 但账本已提交的 Penro 窗口仍在）：下一批必须从账本当前窗口恢复前 8 项折叠并继续推进。
    let fresh_policy = Arc::new(PenroCompactPolicy::default());
    multi_registry.install(fresh_policy.clone())?;
    assert!(fresh_policy.state.lock().unwrap().committed.is_none());

    for i in 10..12 {
        let id = format!("b{i}");
        multi_h.append(call(&id, "workspace.read"), "{}", 10);
        multi_h.append(result(&id), format!("batch payload {i} ").repeat(90), 5_000);
        multi_h.append(ItemKind::User, format!("用户轮 {i}"), 5);
    }
    let (batch2, _) = multi_registry.prepare(&multi_h, &multi_caps, 55_000)?;
    let batch2_folds: Vec<_> = batch2
        .entries
        .iter()
        .filter(|e| matches!(e, WindowEntry::Text { .. }))
        .cloned()
        .collect();
    assert_eq!(batch2_folds.len(), 12, "第二批须承接前 8 项并继续折叠剩余 4 项");
    assert_eq!(
        &batch2_folds[..8],
        batch1_folds.as_slice(),
        "前 8 项已提交摘要须原样承接"
    );
    let committed2 = multi_registry.commit(batch2, &multi_h)?;
    assert_ne!(committed2.id, committed1.id);
    assert!(
        multi_registry.prepare(&multi_h, &multi_caps, 55_000).is_err(),
        "所有旧工作均已折叠后再次压缩应返回无缩减"
    );
    Ok(())
}

fn the_archive_view_is_reversible() -> Result<(), String> {
    let text = r#"{ "value" : 1.00, "nested":[2,3] }"#;
    let view = structure_view::readable(text)?;
    assert!(view.starts_with("@@json-layout "));
    assert_eq!(structure_view::recover_body(&view)?, text);
    assert_eq!(excerpt(text), r#""value": 1.00,"#);
    Ok(())
}

#[test]
fn a_realistic_history_folds_only_authorized_work_and_keeps_the_protected_tail() {
    let items = history();
    let caps = caps(20_000);
    let policy = PenroCompactPolicy::default();
    assert!(policy.should_compact(&TriggerInput {
        caps: &caps,
        used_tokens: 19_000
    }));
    assert!(!policy.should_compact(&TriggerInput {
        caps: &caps,
        used_tokens: 1_000
    }));

    let window = prepare(&policy, &items, &caps, 19_000).expect("已完成的旧工作可折叠");

    // 系统前缀逐字保留；最后一个用户轮及其之后的全部事件逐字保留。
    assert_eq!(window.entries.len(), items.len() - 12 + 1);
    assert_eq!(
        window.entries[0],
        WindowEntry::Verbatim {
            at: items[0].at,
            tokens: items[0].tokens
        }
    );
    for (entry, item) in window.entries[2..].iter().zip(&items[13..]) {
        assert_eq!(
            entry,
            &WindowEntry::Verbatim {
                at: item.at,
                tokens: item.tokens
            }
        );
    }

    let WindowEntry::Text {
        from,
        to,
        text,
        tokens,
    } = &window.entries[1]
    else {
        panic!("折叠区间应是一条派生文本");
    };
    assert_eq!((*from, *to), (items[1].at.seq, items[12].at.seq));
    assert!(
        text.contains("history.query seq 1..=12"),
        "摘录必须标明可回读的原始区间"
    );
    assert!(text.contains("[tool_call]") && text.contains("[assistant]"));
    assert!(!text.contains("open"), "未完成调用不得进入摘录");
    assert!(*tokens > 0);

    assert_eq!(window.carried_calls, vec!["open".to_string()]);
    assert_eq!(window.cost.open_calls, 1);
    assert_eq!(window.cost.model_calls, 0);
    assert_eq!(window.cost.raw_events_covered, items.len() as u64);
    assert!(window.cost.window_tokens < window.cost.source_tokens);
    assert!(window.derivatives.is_empty());
    assert_eq!(window.policy.id, crate::penro::POLICY_ID);

    // 较短的已完成工作块若摘录后净节省不足 minimum_saving，必须逐字保留而不拖垮同批大块折叠。
    let mixed = MemoryHistory::new();
    mixed.append(ItemKind::System, "system", 20);
    mixed.append(call("short1", "workspace.read"), "{}", 10);
    mixed.append(result("short1"), "brief ".repeat(40), 290);
    mixed.append(ItemKind::User, "第一问", 8);
    mixed.append(call("big1", "workspace.read"), "{}", 10);
    mixed.append(result("big1"), "large ".repeat(400), 6000);
    mixed.append(ItemKind::User, "第二问", 8);
    mixed.append(call("short2", "workspace.read"), "{}", 10);
    mixed.append(result("short2"), "brief ".repeat(40), 290);
    mixed.append(ItemKind::User, "第三问", 8);
    mixed.append(call("big2", "workspace.read"), "{}", 10);
    mixed.append(result("big2"), "large ".repeat(400), 6000);
    mixed.append(ItemKind::User, "收尾", 8);
    let mixed_items = mixed.snapshot();
    let mixed_win = prepare(&PenroCompactPolicy::default(), &mixed_items, &caps, 19_000)
        .expect("短块无净节省时应跳过短块并折叠大块");
    let folded_spans: Vec<(u64, u64)> = mixed_win
        .entries
        .iter()
        .filter_map(|e| match e {
            WindowEntry::Text { from, to, .. } => Some((*from, *to)),
            _ => None,
        })
        .collect();
    assert_eq!(
        folded_spans,
        vec![
            (mixed_items[4].at.seq, mixed_items[5].at.seq),
            (mixed_items[10].at.seq, mixed_items[11].at.seq),
        ],
        "仅折叠有净节省的两个大块，保留中间短块原文且不破坏授权顺序"
    );
    assert!(
        mixed_win
            .entries
            .iter()
            .any(|e| matches!(e, WindowEntry::Verbatim { at, .. } if at.seq == mixed_items[2].at.seq))
            && mixed_win
                .entries
                .iter()
                .any(|e| matches!(e, WindowEntry::Verbatim { at, .. } if at.seq == mixed_items[8].at.seq))
    );
}

#[test]
fn protected_or_discontinuous_evidence_cannot_be_folded() {
    let h = MemoryHistory::new();
    h.append(ItemKind::System, "[penro-compact:fold seq 0]", 1000);
    h.append(call("mixed", "bash"), "{}", 20);
    h.append(ItemKind::User, "要保留的用户约束", 10);
    h.append(result("mixed"), "never summarize", 6000);
    h.append(call("ok", "workspace.read"), "{}", 12);
    h.append(result("ok"), "body", 6000);
    h.append(ItemKind::User, "继续", 2);
    let mut items = h.snapshot();
    let policy = PenroCompactPolicy::default();
    let run = |items: &[HistoryItem]| prepare(&policy, items, &caps(20_000), 19_000);
    let w = run(&items).unwrap();
    assert!(
        w.entries[..4]
            .iter()
            .all(|e| matches!(e, WindowEntry::Verbatim { .. }))
    );
    items[5].readable_in_full = false;
    assert_eq!(run(&items), Err(PolicyError::NoReduction));
    items[5].readable_in_full = true;
    items[5].at.seq += 1;
    items[6].at.seq += 1;
    assert_eq!(run(&items), Err(PolicyError::NoReduction));
}

#[test]
fn an_unfinished_call_before_the_last_user_turn_is_never_folded() {
    let h = MemoryHistory::new();
    h.append(ItemKind::System, "system", 20);
    h.append(call("a", "bash"), "{}", 12);
    h.append(result("a"), "body a", 6000);
    h.append(call("b", "bash"), "{}", 12);
    h.append(result("b"), "body b", 6000);
    h.append(pending("live", "bash"), "{}", 12);
    h.append(ItemKind::User, "继续", 8);
    let items = h.snapshot();
    let caps = caps(20_000);

    let window = prepare(&PenroCompactPolicy::default(), &items, &caps, 19_000)
        .expect("已完成的前缀仍可折叠");
    assert_eq!(
        window.entries[0],
        WindowEntry::Verbatim {
            at: items[0].at,
            tokens: items[0].tokens
        }
    );
    let WindowEntry::Text { from, to, text, .. } = &window.entries[1] else {
        panic!("折叠区间应是一条派生文本");
    };
    assert_eq!((*from, *to), (items[1].at.seq, items[4].at.seq));
    assert!(!text.contains("live"));
    assert_eq!(
        window.entries[2],
        WindowEntry::Verbatim {
            at: items[5].at,
            tokens: items[5].tokens
        }
    );
    assert_eq!(
        window.entries[3],
        WindowEntry::Verbatim {
            at: items[6].at,
            tokens: items[6].tokens
        }
    );
    assert_eq!(window.carried_calls, vec!["live".to_string()]);
}

#[test]
fn keep_recent_units_protects_the_newest_foldable_units() {
    let items = history();
    let caps = caps(20_000);
    let policy = PenroCompactPolicy::new(PenroCompactConfig {
        keep_recent_units: 3,
        ..Default::default()
    })
    .expect("配置可用");

    let window = prepare(&policy, &items, &caps, 19_000).expect("更早的前缀仍可折叠");
    let WindowEntry::Text { from, to, .. } = &window.entries[1] else {
        panic!("折叠区间应是一条派生文本");
    };
    assert_eq!((*from, *to), (items[1].at.seq, items[8].at.seq));
    for (entry, item) in window.entries[2..].iter().zip(&items[9..]) {
        assert_eq!(
            entry,
            &WindowEntry::Verbatim {
                at: item.at,
                tokens: item.tokens
            }
        );
    }
}

#[test]
fn a_cancelled_preparation_stops_before_any_decision() {
    let items = history();
    let caps = caps(20_000);
    let policy = PenroCompactPolicy::default();
    let outcome = with_preparation_stop(|| true, || prepare(&policy, &items, &caps, 19_000));
    assert!(
        matches!(outcome, Err(PolicyError::Other(ref message)) if message.contains("cancelled")),
        "取消的准备必须以取消事实结束"
    );
    assert!(matches!(
        prepare(&policy, &items, &self::caps(100), 19_000),
        Err(PolicyError::OverBudget { .. })
    ));
    let state = policy.state.lock().unwrap();
    assert!(state.pending.is_none() && state.committed.is_none());
}

#[test]
fn a_history_without_a_foldable_prefix_reports_no_reduction() {
    let h = MemoryHistory::new();
    h.append(ItemKind::System, "system", 20);
    h.append(ItemKind::User, "只有一轮", 8);
    h.append(call("a", "bash"), "{}", 12);
    h.append(result("a"), "body", 4000);
    let items = h.snapshot();
    let caps = caps(20_000);
    let outcome = prepare(&PenroCompactPolicy::default(), &items, &caps, 19_000);
    assert!(
        matches!(outcome, Err(PolicyError::NoReduction)),
        "{outcome:?}"
    );
    assert_eq!(
        prepare(&PenroCompactPolicy::default(), &[], &caps, 0),
        Err(PolicyError::NoReduction)
    );
}
