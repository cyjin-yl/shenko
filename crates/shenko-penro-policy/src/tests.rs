// SPDX-License-Identifier: Apache-2.0
// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop), adapted in DSH Live Compact v1.3.1.
// Modified for Shenko: ported from JavaScript to Rust (crates/shenko-penro-policy), 2026.

use crate::{fold::*, notice::*, policy::*, presets::*, rates::*, structure_view::*, *};
use serde_json::json;

fn close(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-10, "{a} != {b}");
}
fn node(id: &str, tokens: u64) -> Node {
    let kind = if id.starts_with('x') {
        NodeKind::Summary
    } else if id.starts_with('r') {
        NodeKind::Work
    } else {
        NodeKind::User
    };
    Node {
        id: id.into(),
        kind,
        tokens,
        complete: true,
    }
}
fn config(window: u64) -> PolicyConfig {
    PolicyConfig {
        rates: [1.; 3],
        ..PolicyConfig::new(window)
    }
}
fn active() -> Vec<Node> {
    std::iter::once(node("u", 100))
        .chain((0..21).map(|i| node(&format!("r{i:06}"), 2000)))
        .collect()
}

#[test]
fn reuse_and_offload_feedback_decay_with_quiet_work_and_surviving_weight() {
    let mut e = SessionEstimators::new(Preset::Latest);
    e.observe_reuse(7., false);
    close(e.get_tau(), 7.5 + 0.25 * 7. / std::f64::consts::LN_2);
    let base = e.get_tau();
    e.observe_reuse(100., true);
    let boosted = base * (0.75 + 0.25 * 1.35);
    close(e.get_tau(), boosted);
    e.on_user_turn();
    e.on_user_turn();
    for i in 1..=20 {
        e.observe_step(i as f64 * 100., 12000.);
    }
    close(e.get_tau(), boosted);
    e.on_user_turn();
    e.on_user_turn();
    close(e.get_tau(), base + (boosted - base) * 0.9);
    close(e.get_done_miss_rate(), 0.9);
    let mut extreme = SessionEstimators::new(Preset::Latest);
    extreme.observe_reuse(1e6, false);
    assert_eq!(extreme.get_tau(), 18.);
    for _ in 0..20 {
        extreme.observe_reuse(1e6, false);
    }
    assert_eq!(extreme.get_tau(), 40.);
    extreme.observe_reuse(1., false);
    assert_eq!(extreme.get_tau(), 32.);
    for _ in 0..20 {
        extreme.observe_reuse(1., false);
    }
    assert_eq!(extreme.get_tau(), 4.);
    extreme.observe_step(100., 12000.);
    extreme.observe_reuse(400., false);
    assert_eq!(extreme.get_tau(), 4.);

    let mut e = SessionEstimators::new(Preset::Experimental);
    assert_eq!(e.get_offload_prior(), 0.1);
    let ticket = e.register_offload();
    for _ in 0..10 {
        e.observe_offload(false);
    }
    close(e.get_offload_prior(), 0.95 / 20.);
    e.register_reread(ticket);
    close(e.get_offload_prior(), 1.9 / 20.);
    for _ in 0..100 {
        e.observe_offload(false);
    }
    close(e.get_offload_prior(), 1. / 22.);
    for _ in 0..100 {
        e.observe_offload(true);
    }
    assert_eq!(e.get_offload_prior(), 0.85);
    let state = serde_json::to_value(&e).unwrap();
    close(
        state["offloadAlpha"].as_f64().unwrap() + state["offloadBeta"].as_f64().unwrap(),
        20.,
    );
    assert!(e.observe_reuse(1., true));
    assert!(!e.observe_reuse(1., true));
    for _ in 0..200 {
        e.observe_step(100., 12000.);
    }
    e.observe_compaction(&Compaction::default());
    assert_eq!(e.get_carry_steps(), 45);
}

#[test]
fn pricing_precedence_and_ingress_respect_model_write_and_metadata_costs() {
    let host = Some([2., 1., 4.]);
    assert_eq!(
        resolve_price_rates("step-5", PricingMode::Rates([4., 2., 6.]), host),
        Ok([4., 2., 6.])
    );
    assert!(resolve_price_rates("step-5", PricingMode::Rates([1., 0., 4.]), host).is_err());
    assert_eq!(
        resolve_price_rates("hy4-flash", PricingMode::Auto, host),
        Ok([2., 1., 4.])
    );
    for (id, expected) in [
        ("aa/CLAUDE-opus-4-6-20260101", [5., 0.5, 25.]),
        ("step-5", [0.2, 0.04, 1.15]),
        ("gemini-4-flash-neon", [0.3, 0.03, 2.5]),
        ("unknown", [10., 1., 50.]),
    ] {
        assert_eq!(
            resolve_price_rates(id, PricingMode::Auto, None),
            Ok(expected)
        );
    }
    assert_eq!(
        resolve_pricing_cliff("openai/gpt-5.4-2026-12-31"),
        Some(272000)
    );
    assert_eq!(
        resolve_pricing_cliff("gemini-2.5-pro-preview-05-02"),
        Some(200000)
    );
    assert_eq!(resolve_pricing_cliff("gpt-5.4-1331"), None);
    for model in [
        "DeepSeekAlphaFlash",
        "step-5",
        "hy4-flash",
        "lite",
        "mini",
        "small",
        "nano",
        "haiku",
    ] {
        let tier = resolve_model_conservatism(model, Conservatism::Auto);
        assert!(tier.fidelity_contract && tier.lambda == 2. && tier.active_work_hysteresis == 2.);
        assert_eq!(
            resolve_model_conservatism(model, Conservatism::Standard).lambda,
            1.
        );
    }
    for model in ["gpt-5.4", "step-5", "hy4-flash"] {
        assert_eq!(
            resolve_model_conservatism(&format!("mini/{model}"), Conservatism::Auto),
            resolve_model_conservatism(model, Conservatism::Auto)
        );
    }
    assert_eq!(resolve_preset("vnext"), Ok(Preset::Latest));
    let opts = PolicyOptions {
        lambda: Some(2.),
        conservatism: Some(3.),
        ..Default::default()
    };
    assert!(policy_settings(opts, 1.).is_err());
    assert_eq!(
        policy_settings(
            PolicyOptions {
                preset: Preset::PaperV1,
                ..opts
            },
            5.
        )
        .unwrap()
        .lambda,
        1.
    );

    let rates = [2.5, 0.25, 15.];
    assert_eq!(
        compute_fixed_compaction_cost(rates, 1., 10000., 100., 1000.),
        25000.
    );
    assert_eq!(compute_rework_cost(rates, 1., 10000., 500.), 39600.);
    assert_eq!(compute_fixed_compaction_cost([1.; 3], 1.5, 0., 0., 5.), 3.);
    assert_eq!(round(-1.5), -1.);
    let mut args = Ingress {
        rates,
        carry_calls: 10.,
        ..Default::default()
    };
    assert_eq!(compute_bash_ingress_threshold(&args, 650.), 1300.);
    args.q_offload = 0.;
    for (total, expected) in [(900., false), (1000., false), (2159., false), (2160., true)] {
        assert_eq!(
            should_offload_measured_ingress(&args, total, 1000., Some(990.)),
            expected
        );
    }
    args.latest_tokens = 2e6;
    args.q_offload = 0.8;
    assert!(!should_offload_measured_ingress(
        &args,
        10000.,
        1000.,
        Some(990.)
    ));
    args = Ingress {
        rates: [1.; 3],
        carry_calls: 1.,
        q_offload: 1.,
        ..Default::default()
    };
    assert!(!should_offload_measured_ingress(&args, 700., 175., None));
    assert!(should_offload_measured_ingress(&args, 701., 175., None));
}

fn show(
    p: &mut PolicyController,
    d: &DecisionOutput,
    input: &DecisionInput,
    min_checkpoint_tokens: u64,
) -> Option<FoldNotice> {
    let groups: Vec<_> = input
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| FoldGroup {
            node: n.clone(),
            seqs: vec![i as u64],
            title: String::new(),
        })
        .collect();
    let options = NoticeOptions {
        usable_window: p.config().usable_window,
        pressure: input.latest_tokens,
        min_checkpoint_tokens,
        preset: p.settings().preset,
        fidelity_contract: false,
        ptc_only: false,
    };
    render_fold_notice(p, d, &groups, &options, |_| 1)
}

#[test]
fn upstream_rent_vectors_fire_on_exact_steps_and_keep_the_tail() {
    let mut cfg = config(200000);
    cfg.options.lambda = Some(2.);
    for (mode, key, nodes, rent, due) in [
        (
            Decision::Done,
            "rentDone",
            vec![node("r000000", 5500), node("u", 100)],
            5060.,
            13,
        ),
        (Decision::Active, "rentActive", active(), 34960., 23),
        (
            Decision::Fold,
            "rentSummary",
            vec![node("x000001", 6000), node("x000002", 6000), node("u", 100)],
            7500.,
            10,
        ),
    ] {
        let mut p = PolicyController::new(cfg).unwrap();
        let input = DecisionInput {
            nodes,
            latest_tokens: 30000,
        };
        for step in 1..due {
            let d = p.decide(&input).unwrap();
            assert!(!d.should_notify);
            assert_eq!(serde_json::to_value(&p).unwrap()[key], step as f64 * rent);
        }
        let d = p.decide(&input).unwrap();
        assert_eq!(d.mode, mode);
        show(&mut p, &d, &input, 30).unwrap();
        assert_eq!(serde_json::to_value(&p).unwrap()[key], 0.);
        assert!(validate_deletion_boundary(&d, &d.authorized_ids));
        assert!(!validate_deletion_boundary(&d, &["u".into()]));
        if mode == Decision::Active {
            assert_eq!((d.active_older_tokens, d.protected_count), (38000., 2));
            assert_eq!(d.candidate_ids.len(), 19);
            assert!(
                deletion_boundary_error(&d, &["r000000".into(), "r000002".into()])
                    .unwrap()
                    .contains("skips r000001")
            );
        } else if mode == Decision::Fold {
            assert!(p.decide(&input).unwrap().fold_only_authorized);
            assert_eq!(
                d.notice,
                "[Penro Loop] 2 summaries (12.0K) eligible to fold."
            );
            let mut midpoint = d;
            midpoint.removable_tokens = 1250.;
            assert!(render_decision_notice(&midpoint).contains("(1.3K)"));
        }
    }
}

#[test]
fn braking_prefers_done_then_unlocks_active_and_last_resort_tail() {
    let mut e = SessionEstimators::new(Preset::Latest);
    assert_eq!(e.get_braking_margin(10000., 12000.), 3500.);
    assert_eq!(e.get_braking_margin(100000., 12000.), 12000.);
    e.observe_step(100., 12000.);
    e.on_surface_delta(-50.);
    e.observe_step(350., 12000.);
    close(
        e.get_step_stats().g_mean,
        (480. + 915. + 1584. + 2024. + 300.) / 5.,
    );
    e.observe_step(99999., 12000.);
    assert_eq!(e.get_braking_margin(100000., 12000.), 24000.);
    let mut cfg = config(100000);
    cfg.cliff = Some(70000);
    let mut p = PolicyController::new(cfg).unwrap();
    let mut nodes = active();
    nodes.insert(0, node("r999999", 20000));
    let mut input = DecisionInput {
        nodes,
        latest_tokens: 69000,
    };
    let cliff = p.decide(&input).unwrap();
    assert_eq!(cliff.mode, Decision::Cliff);
    show(&mut p, &cliff, &input, 30).unwrap();
    assert_eq!(p.decide(&input).unwrap().mode, Decision::None);
    p.reset_step_baseline();
    input.latest_tokens = 90000;
    let done = p.decide(&input).unwrap();
    assert!(done.urgent && done.mode == Decision::Urgent);
    assert_eq!(done.candidate_ids, ["r999999"]);
    input.nodes[0].tokens = 500;
    input.latest_tokens = 96000;
    let split = p.decide(&input).unwrap();
    assert!(split.urgent && !split.emergency_tail_relaxed && split.authorized_work_ids.len() > 1);
    assert!(!split.authorized_work_ids.contains(&"r000020".into()));
    input.nodes.truncate(5);
    input.latest_tokens = 99999;
    let last = p.decide(&input).unwrap();
    assert!(last.emergency_tail_relaxed);
    assert_eq!(last.protected_tail_start_id.as_deref(), Some("r000002"));
    assert_eq!((last.protected_count, last.protected_tokens), (1, 2000.));
    show(&mut p, &last, &input, 30).unwrap();
    p.update_config(config(200000)).unwrap();
    let done = p.decide_with_rent(&input, &|_| 1e7).unwrap();
    assert_eq!(done.mode, Decision::Done);
    assert_eq!(done.protected_tail_start_id.as_deref(), Some("r000000"));
    assert_eq!(
        (
            done.protected_count,
            done.protected_tokens,
            done.active_older_tokens
        ),
        (3, 6000., 0.)
    );
    assert_eq!(done.authorized_work_ids, ["r999999"]);
    let notice = show(&mut p, &done, &input, 30).unwrap();
    assert_eq!(
        notice
            .grant
            .entries
            .iter()
            .flatten()
            .map(|g| g.id.as_str())
            .collect::<Vec<_>>(),
        ["r999999"]
    );

    // 空通知不能消费冷却或核销租金，相同压力下仍能通知下一次可行的折叠。
    let mut p = PolicyController::new(config(100000)).unwrap();
    let mut input = DecisionInput {
        nodes: vec![node("r000001", 280), node("u", 100)],
        latest_tokens: 90000,
    };
    let tiny = p.decide(&input).unwrap();
    assert!(tiny.urgent && show(&mut p, &tiny, &input, 30).is_none());
    assert!(
        serde_json::to_value(&p).unwrap()["rentDone"]
            .as_f64()
            .unwrap()
            > 0.
    );
    input.nodes[0].tokens = 10000;
    let retry = p.decide(&input).unwrap();
    assert!(retry.urgent && show(&mut p, &retry, &input, 30).is_some());
    assert!(!p.decide(&input).unwrap().urgent);

    let unfinished = Node {
        complete: false,
        ..node("r000003", 50000)
    };
    let mut nodes = vec![node("r000001", 10000), node("u", 100), unfinished.clone()];
    let inv = inventory_context(&nodes);
    assert_eq!(inv.post_done_suffix_tokens, 50100.);
    let cost = |suffix| compute_fixed_compaction_cost(FALLBACK_RATES, 1., 60100., 1000., suffix);
    assert_eq!(cost(inv.post_done_suffix_tokens) - cost(100.), 450000.);
    nodes.extend([
        node("r000004", 300),
        node("x000005", 1000),
        Node {
            complete: false,
            ..node("x000006", 75)
        },
        unfinished,
    ]);
    let inv = inventory_context(&nodes);
    assert_eq!(inv.post_done_suffix_tokens, 101475.);
    assert_eq!(inv.post_work_suffix_tokens, 101175.);
    assert_eq!(inv.post_summary_suffix_tokens, 50075.);
}

#[test]
fn restored_controller_replays_pruning_piggyback_and_one_step_cooldown() {
    let mut p = PolicyController::new(config(200000)).unwrap();
    let input = DecisionInput {
        nodes: active(),
        latest_tokens: 30000,
    };
    p.on_reuse_observed(8., false);
    p.on_offload_outcome(true);
    p.decide(&input).unwrap();
    let prior = p.get_active_rent();
    assert!(prior > 0.);
    p.on_local_work_pruned(Pool::Active, 3000., 1000.);
    assert_eq!(p.get_active_rent(), prior * 0.75);
    let mut restored: PolicyController =
        serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
    assert_eq!(p, restored);
    assert_eq!(p.decide(&input), restored.decide(&input));
    let state = p.clone();
    assert!(p.decide_with_rent(&input, &|_| f64::NAN).is_err());
    assert_eq!(p, state);
    p.on_compacted(&Compaction {
        kind: CompactionKind::Native,
        ..Default::default()
    });
    assert_eq!(p.get_active_rent(), 0.);
    let input = DecisionInput {
        nodes: vec![
            node("x000001", 3000),
            node("x000002", 4000),
            node("r000001", 5500),
            node("u", 100),
        ],
        latest_tokens: 30000,
    };
    let step = |p: &mut PolicyController| p.decide_with_rent(&input, &|_| 1e7).unwrap();
    assert!(!step(&mut p).should_notify);
    let d = step(&mut p);
    assert!(d.piggyback_fold && d.mode == Decision::Done);
    show(&mut p, &d, &input, 30).unwrap();
    assert_eq!(d.authorized_summary_ids.len(), 2);
    p.on_compacted(&Compaction {
        kind: CompactionKind::Fold,
        pool: Some(Pool::Done),
        ..Default::default()
    });
    assert!(step(&mut p).authorized_summary_ids.is_empty());
}

#[test]
fn reversible_views_preserve_escaped_json_reserved_headers_and_long_utf8_lines() {
    let json = " \r\n{ \t\"名\\\"字\" : [ \"a \\\\ \\\" b,} ]\",1.20e+3, {},true, null ]\r\n}\t ";
    let view = pretty(json);
    assert!(view.starts_with("@@json-layout ") && view.contains("1.20e+3"));
    assert_eq!(recover_body(&view).unwrap(), json);
    for text in [
        json.to_owned(),
        "@@json-layout []\n{}".into(),
        "@@literal-body \"x\"".into(),
        "@@body-parts [1]\n原文".into(),
        "@@ r000015 revision=1\n@@continued 2\n原文".into(),
        "引号\"\\🙂".repeat(650),
        format!("{{\"长\":\"{}\"}}", "🦀".repeat(950)),
    ] {
        let view = readable(&text).unwrap();
        if text.len() >= 3000 {
            assert!(view.contains("@@continued "));
        }
        assert_eq!(recover_body(&view).unwrap().as_bytes(), text.as_bytes());
    }
    let rendered = render(
        &json!([{"type":"text","text":"结果"},{"type":"tool_call","name":"read","arguments":"{}"}]),
    );
    assert_eq!(rendered, "结果\ntool: read\n{}");
    for (a, b) in [
        ("[1,2]", "hello world"),
        ("hello world", json),
        (json, "[ 1, 2 ]"),
        ("@@body-parts [1]", "[1,2]"),
    ] {
        let view = render(&json!([{"type":"text","text":a},{"type":"text","text":b}]));
        let archive = readable_lines(&view, |s| s.len().div_ceil(3)).unwrap();
        assert_eq!(recover_body(&archive).unwrap(), format!("{a}\n{b}"));
    }
    let view = render(
        &json!([{"type":"tool_call","name":"read","arguments":"[1,2]"},{"type":"text","text":"a b"}]),
    );
    assert_eq!(recover_body(&view).unwrap(), "tool: read\n[1,2]\na b");
    assert!(recover_body("@@continued 4\n\"a\"").is_err());
    assert!(readable_lines("x", |_| 3000).is_err());
}

fn change(id: &str, text: Option<&str>) -> FoldChange {
    FoldChange {
        start_id: id.into(),
        end_id: None,
        text: text.map(str::to_owned),
        override_summary: None,
        correction: None,
    }
}
fn fixture(changes: Vec<FoldChange>) -> FoldValidationInput {
    let ids = [
        "r000009", "r000001", "r000007", "x000003", "x000002", "x000004",
    ];
    let groups = ids
        .iter()
        .enumerate()
        .map(|(i, id)| FoldGroup {
            node: node(id, 1000),
            seqs: vec![10 + i as u64 * 2],
            title: String::new(),
        })
        .collect::<Vec<_>>();
    FoldValidationInput {
        preset: Preset::Latest,
        grant: FoldGrant {
            entries: groups
                .iter()
                .map(|g| {
                    vec![GrantedGroup {
                        id: g.node.id.clone(),
                        seqs: g.seqs.clone(),
                    }]
                })
                .collect(),
            fold_only_authorized: false,
        },
        surface_seqs: groups.iter().flat_map(|g| g.seqs.clone()).collect(),
        balanced_before: vec![true; 6],
        balanced_after: vec![true; 6],
        outer_seq: 30,
        retained_tokens: vec![50; changes.len()],
        changes,
        groups,
        todo_updates: vec![],
    }
}
fn first_pair(mut input: FoldValidationInput) -> FoldValidationInput {
    let second = input.grant.entries.remove(1);
    input.grant.entries[0].extend(second);
    input
}
fn rejects(input: &FoldValidationInput, expected: &str) {
    let error = validate_fold_changes(input).unwrap_err();
    assert!(
        error.reason.contains(expected),
        "{} should contain {expected}",
        error.reason
    );
}

#[test]
fn fold_plans_and_feedback_charge_transfers_separately_from_mixed_folds() {
    let mut e = SessionEstimators::new(Preset::Latest);
    let fold = Compaction {
        kind: CompactionKind::Fold,
        pool: Some(Pool::Done),
        removed_tokens: 8000,
        removed_summary_tokens: Some(2000),
        summary_tokens: 680,
        ..Default::default()
    };
    e.observe_compaction(&fold);
    assert_eq!(e.expected_fold_out(2000., false), 800.);
    assert_eq!(e.expected_fold_out(2000., true), 620.);
    assert_eq!(e.get_compact_out(), 1000.);
    e.observe_compaction(&Compaction {
        kind: CompactionKind::Delete,
        ..fold.clone()
    });
    assert_eq!(e.get_summary_ratio(), 0.08);
    e.observe_compaction(&Compaction {
        kind: CompactionKind::Append,
        removed_tokens: 1000,
        summary_tokens: 9000,
        ..Default::default()
    });
    assert_eq!(e.get_compact_out(), 2050.);
    assert_eq!(e.expected_summary_out(1000.), 161.);
    let mut paper = SessionEstimators::new(Preset::PaperV1);
    paper.observe_compaction(&fold);
    assert_eq!(paper.get_compact_out(), 904.);
    assert_eq!(paper.expected_fold_out(2000., true), 650.);

    let input = fixture(vec![
        change("r000009..r000001", Some("  合并  ")),
        change("r000007", None),
    ]);
    let plans = validate_fold_changes(&first_pair(input)).unwrap().plans;
    assert_eq!(plans[0].seqs, [10, 12]);
    assert_eq!(plans[0].text.as_deref(), Some("合并"));
    assert_eq!(plans[0].observation.removed_tokens, 2000);
    assert_eq!(plans[1].observation.kind, CompactionKind::Delete);
    let mut input = fixture(vec![
        change("x000003", None),
        change("x000002", Some("转移")),
    ]);
    input.retained_tokens = vec![50, 1694];
    let batch = validate_fold_changes(&input).unwrap();
    assert_eq!(batch.observations.len(), 1);
    let mut p = PolicyController::new(config(100000)).unwrap();
    let mut step = DecisionInput {
        nodes: vec![],
        latest_tokens: 10000,
    };
    p.decide(&step).unwrap();
    p.on_fold_committed(&batch);
    close(p.estimators().get_fold_ratio(), 0.7 * 0.4 + 0.3 * 0.872);
    step.latest_tokens = 9844;
    p.decide(&step).unwrap();
    close(
        p.estimators().get_step_stats().g_mean,
        (480. + 915. + 1584. + 2024. + 100.) / 5.,
    );
    input.preset = Preset::PaperV1;
    rejects(&input, "minimumSaving");
    input.preset = Preset::Experimental;
    input.changes[1].override_summary = Some(true);
    input.retained_tokens[1] += 1;
    rejects(&input, "minimumSaving 256");
    let mut mixed = input.clone();
    mixed.groups.push(FoldGroup {
        node: node("r000008", 1000),
        seqs: vec![22],
        title: String::new(),
    });
    mixed.grant.entries.push(vec![GrantedGroup {
        id: "r000008".into(),
        seqs: vec![22],
    }]);
    mixed.surface_seqs.push(22);
    mixed.balanced_before.push(true);
    mixed.balanced_after.push(true);
    mixed.changes.push(change("r000008", None));
    mixed.retained_tokens = vec![50, 3300, 50];
    rejects(&mixed, "removed 2000, retained 3350");
    mixed.retained_tokens[1] = 1694;
    assert_eq!(validate_fold_changes(&mixed).unwrap().observations.len(), 2);
    input.changes.remove(0);
    input.retained_tokens.remove(0);
    assert!(validate_fold_changes(&input).is_ok());
    input.changes[0].start_id = "x000003..x000002".into();
    input.grant.entries.remove(4);
    input.grant.entries[3].push(GrantedGroup {
        id: "x000002".into(),
        seqs: vec![18],
    });
    rejects(&input, "single summary");
}

#[test]
fn fold_rejections_identify_the_actual_blocked_span_or_field() {
    let one = |id| fixture(vec![change(id, None)]);
    rejects(&fixture(vec![]), "1–8");
    rejects(&fixture(vec![change("r000009", None); 9]), "1–8");
    rejects(&one("r42"), "Invalid fold ID");
    rejects(&one("x000000"), "Unknown fold ID x000000");
    rejects(&one("r000001..r000009"), "precedes");
    rejects(
        &fixture(vec![change("r000001", None), change("r000001", None)]),
        "Overlapping ranges",
    );
    rejects(
        &fixture(vec![change("r000009", None), change("r000007", None)]),
        "skips r000001",
    );
    rejects(
        &fixture(vec![change("x000003", None), change("x000004", None)]),
        "skips x000002",
    );
    rejects(&one("r000007..x000003"), "one entire listed entry");
    rejects(&one("r000009..r000001"), "one entire listed entry");
    rejects(&first_pair(one("r000009")), "one entire listed entry");
    rejects(
        &fixture(vec![change("x000002", None), change("x000003", None)]),
        "listed order",
    );
    rejects(
        &fixture(vec![change("x000003", None), change("r000007", None)]),
        "listed order",
    );
    rejects(
        &first_pair(fixture(vec![
            change("r000009..r000001", None),
            change("r000001", None),
        ])),
        "one entire listed entry",
    );
    let mut bad = one("r000009..r000007");
    bad.grant.entries.remove(1);
    rejects(&bad, "one entire listed entry");
    let mut bad = one("r000001");
    bad.grant.entries.remove(1);
    rejects(&bad, "unlisted group r000001");
    let mut bad = one("r000009");
    bad.grant.fold_only_authorized = true;
    rejects(&bad, "Summary-only");
    let mut bad = first_pair(one("r000009..r000001"));
    bad.balanced_after[1] = false;
    rejects(&bad, "unpaired tool call");
    bad.balanced_after[1] = true;
    bad.surface_seqs.insert(1, 11);
    rejects(&bad, "not contiguous");
    bad.surface_seqs.remove(1);
    bad.groups[1].seqs[0] = 15;
    rejects(&bad, "stale group r000001");
    for (text, expected) in [
        (" ", "non-empty"),
        ("<penro_directory>", "penro_directory"),
        ("</penro_directory>", "penro_directory"),
        (&"a".repeat(32001), "32000"),
    ] {
        rejects(&fixture(vec![change("r000009", Some(text))]), expected);
    }
    let mut bad = one("r000009");
    bad.retained_tokens[0] = 745;
    rejects(&bad, "minimumSaving 256");
    bad.groups[0].node.tokens = 30001;
    bad.retained_tokens[0] = 29701;
    rejects(&bad, "minimumSaving 301");
    let mut stale = fixture(vec![change("r000009", None), change("r000007", None)]);
    stale.groups.remove(1);
    rejects(&stale, "listed group r000001 is missing");
    assert!(serde_json::from_value::<FoldChange>(json!({"start_id":"r000009"})).is_err());
    let mut bad = fixture(vec![change("r000009", None), change("r000001", None)]);
    bad.todo_updates = vec![
        TodoUpdate {
            surface_index: 1,
            open: false,
        },
        TodoUpdate {
            surface_index: 0,
            open: false,
        },
        TodoUpdate {
            surface_index: 2,
            open: true,
        },
    ];
    rejects(&bad, "Combined fold");
}

#[test]
fn notice_trimming_grants_only_ranges_that_were_actually_shown() {
    let mut input = fixture(vec![change("x000003", None)]);
    let mut groups = input.groups.clone();
    groups.insert(
        3,
        FoldGroup {
            node: node("u", 100),
            seqs: vec![15],
            title: String::new(),
        },
    );
    let mut p = PolicyController::new(config(100000)).unwrap();
    let d = p
        .decide_with_rent(
            &DecisionInput {
                nodes: groups.iter().map(|g| g.node.clone()).collect(),
                latest_tokens: 10000,
            },
            &|_| 1e7,
        )
        .unwrap();
    assert!(d.piggyback_fold);
    assert!(validate_deletion_boundary(
        &d,
        &["r000007".into(), "x000003".into()]
    ));
    assert!(!validate_deletion_boundary(
        &d,
        &["x000003".into(), "r000007".into()]
    ));
    let options = NoticeOptions {
        usable_window: 100000,
        pressure: 10000,
        min_checkpoint_tokens: 30,
        preset: Preset::Latest,
        fidelity_contract: true,
        ptc_only: false,
    };
    let notice = render_fold_notice(&mut p, &d, &groups, &options, |s| {
        if s.contains("x000003") { 801 } else { 800 }
    })
    .unwrap();
    assert!(notice.text.contains("r000009..r000007") && notice.text.contains(FIDELITY_CONTRACT));
    assert_eq!(notice.grant.entries.len(), 1);
    assert_eq!(notice.grant.entries[0].len(), 3);
    input.grant = notice.grant;
    rejects(&input, "unlisted group x000003");
}
