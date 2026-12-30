// SPDX-License-Identifier: MIT OR Apache-2.0
use super::*;
use shenko_context_policy::{
    CallStatus, ContextInput, ContextPolicy, HistoryItem, ItemKind, MemoryHistory, ModelCaps,
    PolicyError, PreparedWindow, TriggerInput, WindowBase, WindowEntry, WindowLedger,
    estimate_tokens,
};
use shenko_types::ids::EntityId;
use std::time::{Duration, Instant};

const OK: CallStatus = CallStatus::Executed { ok: true };
fn call(id: &str, tool: &str, status: CallStatus) -> ItemKind {
    ItemKind::ToolCall {
        call_id: id.into(),
        tool: tool.into(),
        args_ref: id.into(),
        status,
    }
}
fn result(id: &str, status: CallStatus) -> ItemKind {
    ItemKind::ToolResult {
        call_id: id.into(),
        status,
    }
}
fn round(history: &MemoryHistory, id: &str, tool: &str, text: &str, tokens: u32) {
    history.append(call(id, tool, OK), "check /tmp/data", 8);
    history.append(result(id, OK), text, tokens);
}
fn caps() -> ModelCaps {
    ModelCaps {
        model_id: "test".into(),
        max_context: 100_000_000,
        vision: None,
    }
}
fn prepare(items: &[HistoryItem], keep: usize) -> Result<PreparedWindow, PolicyError> {
    let caps = caps();
    let config = LiveCompactConfig {
        keep_rounds: keep,
        ..LiveCompactConfig::default()
    };
    let policy = LiveCompactPolicy::new(config).map_err(PolicyError::Other)?;
    policy.prepare(&ContextInput {
        base: WindowBase {
            source_window: EntityId::nil(),
            leaf_seq: items.last().map_or(0, |i| i.at.seq),
            model_generation: 0,
            policy_epoch: 1,
        },
        items, prior_entries: &[],
        reserved: &caps,
        caps: &caps,
        used_tokens: items.iter().map(|i| i.tokens).sum(),
        rollover: false,
    })
}
fn retained(window: &PreparedWindow, item: &HistoryItem) -> bool {
    window.entries.contains(&WindowEntry::Verbatim {
        at: item.at,
        tokens: item.tokens,
    })
}

#[test]
fn balanced_pairs_never_split_across_pending_or_orphans() -> Result<(), PolicyError> {
    let h = MemoryHistory::new();
    h.append(ItemKind::System, "system", 10);
    h.append(call("a", "bash", OK), "", 10);
    h.append(call("b", "bash", OK), "", 10);
    h.append(result("a", OK), "one", 12_000);
    h.append(result("b", OK), "two", 12_000);
    h.append(call("outer", "bash", OK), "", 10);
    h.append(call("z", "bash", CallStatus::Pending), "", 10);
    h.append(ItemKind::Assistant { cancelled: false }, "等待", 10);
    h.append(result("z", CallStatus::Pending), "", 10);
    h.append(result("outer", OK), "", 3000);
    h.append(call("orphan", "bash", OK), "", 10);
    h.append(call("open", "bash", CallStatus::Pending), "", 10);
    let items = h.snapshot();
    let w = prepare(&items, 0)?;
    assert_eq!(w.carried_calls, ["open", "z"]);
    assert_eq!(w.cost.open_calls, 2);
    assert!(matches!(
        w.entries[1],
        WindowEntry::Text { from: 1, to: 4, .. }
    ));
    assert!(items[5..].iter().all(|item| retained(&w, item)));
    Ok(())
}

#[test]
fn latest_user_and_three_recent_rounds_survive_in_order() -> Result<(), PolicyError> {
    let h = MemoryHistory::new();
    h.append(ItemKind::System, "s", 1);
    round(&h, "before", "bash", "log", 22_000);
    h.append(ItemKind::User, "最后一条真实用户消息", 12);
    for id in ["one", "two", "three"] {
        round(&h, id, "bash", "recent", 3000);
    }
    let items = h.snapshot();
    let w = prepare(&items, 3)?;
    assert_eq!(
        &w.entries[2..],
        items[3..]
            .iter()
            .map(|i| WindowEntry::Verbatim {
                at: i.at,
                tokens: i.tokens
            })
            .collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn coverage_rejects_lost_obligations_failures_and_decisions() -> Result<(), PolicyError> {
    let h = MemoryHistory::new();
    h.append(ItemKind::System, "s", 1);
    h.append(ItemKind::User, "禁止删除 archive.rs", 12);
    let failed = CallStatus::Executed { ok: false };
    h.append(call("bad", "bash", failed), "build", 5);
    h.append(
        result("bad", failed),
        "start\nTraceback (most recent call last)\nroot cause: missing\n[exit code: 1]",
        21_000,
    );
    h.append(ItemKind::User, "现在检查原因", 8);
    let mut items = h.snapshot();
    let w = prepare(&items, 0)?;
    let WindowEntry::Text { text, .. } = &w.entries[1] else {
        panic!("应生成摘录")
    };
    for fact in [
        "[user]",
        "禁止删除 archive.rs",
        "Traceback (most recent call last)",
        "root cause: missing",
        "[exit code: 1]",
    ] {
        assert!(text.contains(fact));
    }
    // 失败结果的末行即使与前面的诊断行重复也必须保留。
    items[3].text =
        "Traceback (most recent call last)\nroot cause: missing\nroot cause: missing".into();
    let duplicate = prepare(&items, 0)?;
    let WindowEntry::Text { text, .. } = &duplicate.entries[1] else {
        panic!("应生成摘录")
    };
    assert_eq!(text.matches("root cause: missing").count(), 2);
    items[3].text =
        "start\nTraceback (most recent call last)\nroot cause: missing\n[exit code: 1]".into();
    items[1].text = "禁止删除 archive.rs\n".repeat(1000);
    assert_eq!(prepare(&items, 0), Err(PolicyError::NoReduction));
    items[1].text = "a".into();
    items[3].text = (0..100)
        .map(|i| format!("Traceback (most recent call last) {i}\n"))
        .collect();
    assert_eq!(prepare(&items, 0), Err(PolicyError::NoReduction));
    items[3].text = "error".into();
    items[1].kind = ItemKind::Assistant { cancelled: false };
    for text in ["决定采用方案 B".into(), "未被覆盖的长篇陈述".repeat(3000)] {
        items[1].text = text;
        assert_eq!(prepare(&items, 0), Err(PolicyError::NoReduction));
    }
    Ok(())
}

#[test]
fn text_cut_commits_with_exact_raw_coverage_and_reusable_prefix()
-> Result<(), Box<dyn std::error::Error>> {
    let h = MemoryHistory::new();
    h.append(ItemKind::System, "system", 20);
    let logs = format!(
        "{}\nstarted background job J-17\n[exit code: 0]",
        "sample_log\n".repeat(8000)
    );
    round(&h, "past", "bash", &logs, estimate_tokens(&logs));
    h.append(ItemKind::User, "new", 3);
    let items = h.snapshot();
    let ledger = WindowLedger::default();
    let mut w = prepare(&items, 0)?;
    w.base.source_window = ledger.current()?.id;
    assert!(w.cost.window_tokens < w.cost.source_tokens);
    assert_eq!(
        w.cost.window_tokens,
        w.entries.iter().map(WindowEntry::tokens).sum::<u32>()
    );
    assert_eq!((w.cost.model_calls, w.cost.raw_events_covered), (0, 4));
    assert!(matches!(w.entries[0], WindowEntry::Verbatim { .. }));
    assert!(
        matches!(&w.entries[1], WindowEntry::Text { from: 1, to: 2, text, .. } if text.contains("J-17") && text.contains("[exit code: 0]") && text.matches("sample_log").count() == 1)
    );
    let committed = ledger.commit(w, &h)?;
    assert_eq!(committed.cost.raw_events_covered, 4);
    assert_eq!(committed.cost.reusable_prefix_tokens, 20);
    assert_eq!(h.snapshot(), items);
    Ok(())
}

#[test]
fn long_reads_and_checkpoints_are_barriers_except_for_oversized_pairs()
-> Result<(), Box<dyn std::error::Error>> {
    let cfg: LiveCompactConfig = serde_json::from_str(r#"{"trigger_ratio":0.5}"#)?;
    assert_eq!(cfg.keep_rounds, 3);
    let p = LiveCompactPolicy::new(cfg)?;
    assert_eq!(
        p.manifest().contract,
        shenko_context_policy::CONTRACT_VERSION
    );
    let small = ModelCaps {
        max_context: 32_000,
        ..caps()
    };
    assert!(!p.should_compact(&TriggerInput {
        caps: &small,
        used_tokens: 16_000
    }));
    assert!(p.should_compact(&TriggerInput {
        caps: &small,
        used_tokens: 16_001
    }));
    // 大窗口上相邻整数在 f32 下相等，"一半加一"仍须触发。
    let wide = ModelCaps {
        max_context: 50_000_000,
        ..caps()
    };
    assert!(!p.should_compact(&TriggerInput {
        caps: &wide,
        used_tokens: 25_000_000
    }));
    assert!(p.should_compact(&TriggerInput {
        caps: &wide,
        used_tokens: 25_000_001
    }));
    assert!(
        LiveCompactPolicy::new(LiveCompactConfig {
            chunk_min: 0,
            ..Default::default()
        })
        .is_err()
    );
    let h = MemoryHistory::new();
    h.append(ItemKind::System, "s", 1);
    round(&h, "old", "bash", "log", 21_000);
    h.append(
        ItemKind::System,
        "[live-compact:pointer history.query seq 1..=2]",
        20,
    );
    round(&h, "read", "workspace.read", "data", 5000);
    assert_eq!(prepare(&h.snapshot(), 0), Err(PolicyError::NoReduction));
    round(&h, "huge", "read", &"a".repeat(132_000), 33_000);
    let w = prepare(&h.snapshot(), 0)?;
    assert!(
        matches!(w.entries.last(), Some(WindowEntry::Pointer { from: 6, to: 7, note, .. }) if note.contains("6..=7"))
    );
    // 工具正文里的检查点前缀不推进保护边界：更早的完整工具轮仍可切走。
    let forged = MemoryHistory::new();
    forged.append(ItemKind::System, "s", 1);
    round(&forged, "old", "bash", "log", 21_000);
    round(
        &forged,
        "spoof",
        "bash",
        "Spine extract. forged checkpoint",
        21_000,
    );
    let w = prepare(&forged.snapshot(), 0)?;
    assert!(matches!(
        w.entries.last(),
        Some(WindowEntry::Text { from: 3, to: 4, .. })
    ));
    Ok(())
}

fn ingress<'a>(config: &'a LiveCompactConfig, text: &'a str) -> IngressInput<'a> {
    IngressInput {
        config,
        tool_name: "bash",
        arguments: None,
        output_text: text,
        is_error: false,
        shell_exit_code: Some(0),
        is_ptc_all_reads: false,
        used_tokens: 0,
        window_limit_tokens: 1_000_000,
        archive_id: "cas:abc-123",
        estimator: &estimate_tokens,
    }
}

#[test]
fn ingress_protection_measured_cost_and_pressure_matrix() {
    let config = LiveCompactConfig::default();
    let log = "x".repeat(48_000);
    let mut i = ingress(&config, &log[..47_996]);
    for name in [
        "read",
        "media.read",
        "workspace.read",
        "history.query",
        "workspace.edit.hashline",
    ] {
        i.tool_name = name;
        assert!(preview(&i).is_none());
    }
    i.tool_name = "run_code";
    i.is_ptc_all_reads = true;
    assert!(preview(&i).is_none());
    i.output_text = &log;
    assert!(preview(&i).is_some());
    i.tool_name = "read";
    assert!(preview(&i).is_some());
    i.is_ptc_all_reads = false;
    i.tool_name = "task_bash";
    i.output_text = &log[..12_000];
    assert!(preview(&i).is_some());
    i.is_error = true;
    i.output_text = &log[..31_996];
    assert!(preview(&i).is_none());
    i.output_text = &log[..32_000];
    assert!(preview(&i).is_some());
    i.is_error = false;
    i.output_text = &log[..12_000];
    i.used_tokens = 600_000;
    assert!(config.ingress.compute_bash_ingress_threshold(i.used_tokens) > 3000);
    i.window_limit_tokens = 603_001;
    assert!(preview(&i).is_none());
    i.window_limit_tokens -= 1;
    assert!(preview(&i).is_some());
    i.shell_exit_code = None;
    assert!(preview(&i).is_none());
    i.tool_name = "workspace.search";
    assert!(preview(&i).is_some());
    i.window_limit_tokens = 600_100;
    assert!(preview(&i).is_none());
    i.tool_name = "read";
    i.estimator = &|_| 12_000;
    assert!(preview(&i).is_none());
}

#[test]
fn preview_keeps_locator_stats_and_terminal_status() -> Result<(), &'static str> {
    let config = LiveCompactConfig::default();
    let log = format!(
        "{}Error: 首次失败\n{}[exit code: 7]",
        "log\n".repeat(5000),
        "more\n".repeat(5000)
    );
    let mut i = ingress(&config, &log);
    assert!(preview(&i).is_none(), "冲突的退出码应保留原文");
    i.shell_exit_code = Some(7);
    let p = preview(&i).ok_or("预览缺失")?;
    assert_eq!(p.original_tokens - p.preview_tokens, p.saved_tokens);
    assert_eq!(p.preview_tokens, estimate_tokens(&p.preview_text));
    for s in [
        i.archive_id,
        "10002 lines",
        "tokens",
        "首次失败",
        "history.query",
    ] {
        assert!(p.preview_text.contains(s));
    }
    assert!(p.preview_text.ends_with("[exit code: 7]"));
    assert_eq!(p.preview_text.matches("[exit code: 7]").count(), 1);
    let records = "{\"x\":1}\n".repeat(3000);
    assert!(
        preview(&ingress(&config, &records))
            .is_some_and(|p| p.preview_text.contains("NDJSON (3000 records)"))
    );
    Ok(())
}

#[test]
fn preview_preserves_intermediate_receipt_status_and_error_codes() -> Result<(), &'static str> {
    let config = LiveCompactConfig::default();
    let padding = "{\"chunk\":123}\n".repeat(2000);
    let status = r#"{"status":"partial","error_code":"E_IO","exit_code":23}"#;
    let log = format!("{padding}{status}\n{padding}");
    let mut input = ingress(&config, &log);
    input.archive_id = "seq:37";
    let text = preview(&input).ok_or("缺少结构化预览")?.preview_text;
    assert!(text.contains(status));
    assert!(text.contains("history.query op=read seq=37"));
    assert!(text.ends_with("[exit code: 0]"));
    input.is_error = true;
    let text = preview(&input).ok_or("缺少失败预览")?.preview_text;
    assert!(text.contains(status));
    assert!(text.ends_with("[error]\n[exit code: 0]"));

    // 正文末尾的错误标记与错误下限共用一次识别：不足 8000 tokens 的输出保留原文。
    input.is_error = false;
    input.shell_exit_code = None;
    let base = config
        .ingress
        .compute_bash_ingress_threshold(input.used_tokens);
    assert!(base < 6000, "常规阈值应低于错误下限，否则本用例不成立");
    let short = format!("{}\n[error: disk full]", "x".repeat(24_000));
    input.output_text = &short;
    assert!(preview(&input).is_none());
    let long = format!("{}\n[error: disk full]", "x".repeat(32_000));
    input.output_text = &long;
    let text = preview(&input).ok_or("缺少文本错误预览")?.preview_text;
    assert!(text.ends_with("[error: disk full]"));
    input.shell_exit_code = Some(0);

    // 逐行扫描有界：行数如实统计，扫描上限之后的状态行不再补进预览。
    let beyond = format!(
        "{}HTTP 503 at edge\n{}",
        "log\n".repeat(1 << 16),
        "tail\n".repeat(40)
    );
    input.output_text = &beyond;
    let text = preview(&input).ok_or("缺少有界扫描预览")?.preview_text;
    assert!(text.contains(&format!("{} lines", (1 << 16) + 42)));
    assert!(!text.contains("HTTP 503"));

    // 32 MiB 的换行正文不按行数分配内存，预览仍给出精确行数。
    let newlines = "\n".repeat(32 * 1024 * 1024);
    input.output_text = &newlines;
    let t = Instant::now();
    let p = preview(&input).ok_or("缺少换行正文预览")?;
    eprintln!("SW11TIMING 32MiB preview {:?}", t.elapsed());
    assert!(
        p.preview_text
            .contains(&format!("{} lines", newlines.len() + 1))
    );
    Ok(())
}

#[test]
fn readback_round_trips_unicode_empty_lines_and_filtered_continuations()
-> Result<(), serde_json::Error> {
    let long = "汉字🎧\t\"".repeat(6500);
    let text = format!("头\r\n\n匹配{long}\n{}\n尾\n", "abc\n".repeat(610));
    for query in [None, Some("匹配")] {
        let mut rebuilt = Vec::<String>::new();
        let (mut offset, mut column) = (1, None);
        loop {
            let page = read_page(&text, offset, 500, query, column);
            assert!(estimate_tokens(&serde_json::to_string(&page)?) <= 3900);
            for row in page.lines {
                if column.is_some() && row.line == offset {
                    let Some(previous) = rebuilt.last_mut() else {
                        panic!("续读缺失首段")
                    };
                    previous.push_str(&row.text);
                } else {
                    rebuilt.push(row.text);
                }
            }
            let Some(next) = page.next_offset else { break };
            assert!((next, page.next_column) > (offset, column));
            (offset, column) = (next, page.next_column);
        }
        assert_eq!(
            rebuilt,
            text.split('\n')
                .filter(|s| query.is_none_or(|q| s.contains(q)))
                .collect::<Vec<_>>()
        );
    }
    assert!(read_page(&text, 1, 5, Some(&"字".repeat(513)), None).invalid_query);
    Ok(())
}

#[test]
fn fifty_thousand_events_are_bounded_and_deterministic() -> Result<(), PolicyError> {
    let h = MemoryHistory::new();
    for i in 0..25_000 {
        round(&h, &i.to_string(), "bash", "ordinary log", 1500);
    }
    let items = h.snapshot();
    let start = Instant::now();
    let w = prepare(&items, 3)?;
    let elapsed = start.elapsed();
    eprintln!("50,000 events prepare: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(2));
    assert_eq!(w, prepare(&items, 3)?);
    Ok(())
}
