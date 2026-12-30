//! Snapcompact and budget compact as two independent Cordis plugins: honest
//! capability gating, fallback, and uninstalling one without the other.
use std::sync::Arc;

use shenko_compact_budget::{BudgetCompactPlugin, BudgetConfig};
use shenko_compact_snap::{SnapCompact, SnapCompactPlugin, SnapConfig};
use shenko_context_policy::{
    Availability, ContextInput, ContextPolicy, ContextPolicyHost, ItemKind, MemoryHistory,
    MemoryWindowLog, ModelCaps, PolicyError, PolicyRegistry, Projected, StoreWindowLog, VisionCaps,
    WindowAppend, WindowBase, WindowEntry, WindowLedger, WindowLog,
};
use shenko_kernel::{FiberHandle, PluginRegistry};
use shenko_store::Store;
use shenko_types::ids::EntityId;
use tokio_util::sync::CancellationToken;

fn history(text: impl Fn(usize) -> String) -> MemoryHistory {
    let history = MemoryHistory::new();
    history.append(ItemKind::System, "system prompt", 100);
    for n in 0..60 {
        history.append(ItemKind::User, text(n), 200);
        history.append(ItemKind::ToolCall {
            call_id: format!("c{n}"),
            tool: "shell".into(),
            args_ref: format!("ledger://call/c{n}"),
            status: shenko_context_policy::CallStatus::Executed { ok: true },
        }, "cargo test -p shenko-store", 20);
        history.append(ItemKind::ToolResult {
            call_id: format!("c{n}"),
            status: shenko_context_policy::CallStatus::Executed { ok: true },
        }, "x".repeat(5000), 1200);
    }
    history
}

const VISION: ModelCaps = ModelCaps {
    model_id: String::new(),
    max_context: 131072,
    vision: Some(VisionCaps {
        max_image_context: 32768,
        patch_px: 28,
        max_images_per_request: None,
        video_clip_frames: None,
    }),
};

/// Host plus both strategies; returns snapcompact's Fiber for disposal.
async fn host_with_both() -> (PluginRegistry, Arc<PolicyRegistry>, FiberHandle) {
    let host = PluginRegistry::new(CancellationToken::new());
    let registry = Arc::new(PolicyRegistry::new());
    host.spawn(ContextPolicyHost, registry.clone()).await.unwrap();
    let snap = host.spawn(SnapCompactPlugin, SnapConfig::default()).await.unwrap();
    host.spawn(BudgetCompactPlugin, BudgetConfig::default()).await.unwrap();
    registry.set_preference(vec!["snapcompact".into(), "budget-compact".into()]);
    (host, registry, snap)
}

#[tokio::test(flavor = "multi_thread")]
async fn without_usable_vision_snapcompact_reports_and_budget_takes_over() {
    let (host, registry, _snap) = host_with_both().await;
    let text_only = ModelCaps { model_id: "text-only".into(), max_context: 131072, vision: None };
    let h = history(|n| format!("step {n}: fix path crates/shenko-store/src/lib.rs:{n}"));
    let items = h.snapshot();
    let used = items.iter().map(|i| i.tokens).sum();

    let (window, attempts) = registry.prepare(&h, &text_only, used).unwrap();
    assert!(matches!(&attempts[0].outcome, Err(PolicyError::Unavailable(_))));
    assert_eq!(window.policy.id, "budget-compact");

    // Vision present, but records are mostly outside the BMP (no Unifont glyph):
    // reported unreadable, never shipped as a frame, budget falls in.
    let emoji = history(|n| format!("{n} 🚀🔥✅🎉🙏🤖"));
    let (window, attempts) = registry.prepare(&emoji, &VISION, used).unwrap();
    assert!(matches!(&attempts[0].outcome, Err(PolicyError::FrameUnreadable(_))));
    assert_eq!(window.policy.id, "budget-compact");
    host.stop().await.unwrap();
}

/// One old record carries a few characters outside the BMP (production seq 333:
/// `@3914024488 👉👈`, 2 of 82 non-whitespace characters). Unifont has no glyph
/// for U+1F449/U+1F448, but escaping keeps the frame legible, so the strategy
/// stays usable instead of refusing the whole window forever.
#[tokio::test(flavor = "multi_thread")]
async fn a_few_non_bmp_characters_are_escaped_and_keep_the_strategy_usable() {
    let (host, registry, _snap) = host_with_both().await;
    // 2 of 82 non-whitespace characters have no frame glyph, as in seq 333.
    let emoji_record = format!("@{} {}👉👈{}", "3914024488", "旧".repeat(34), "新".repeat(35));
    let glyph_less = |text: &str| text
        .chars()
        .filter(|c| !c.is_whitespace() && !shenko_compact_snap::render::has_glyph(*c))
        .count();
    assert_eq!(emoji_record.chars().filter(|c| !c.is_whitespace()).count(), 82);
    assert_eq!(glyph_less(&emoji_record), 2);
    let h = history(|n| if n == 3 { emoji_record.clone() } else {
        format!("第{n}步：检查 seq {n} 的历史消息")
    });
    let items = h.snapshot();
    let used = items.iter().map(|i| i.tokens).sum();

    let (prepared, attempts) = registry.prepare(&h, &VISION, used).unwrap();
    assert_eq!(prepared.policy.id, "snapcompact", "attempts: {attempts:?}");
    assert!(!prepared.derivatives.is_empty(), "the middle history is still archived as frames");
    // The two glyph-less characters are escaped, not boxed and not dropped.
    assert_eq!(prepared.cost.unrenderable_chars, 2);
    // Every frame is introduced by a pointer back to its raw range.
    let first_image = prepared.entries.iter().position(|e| matches!(e, WindowEntry::Image { .. }));
    assert!(matches!(prepared.entries[first_image.unwrap() - 1], WindowEntry::Pointer { .. }));
    // The escape marker is pure ASCII and legible in the frame font itself.
    let marker = shenko_compact_snap::render::escape('👉');
    assert_eq!(marker, "[U+1F449]");
    assert_eq!(shenko_compact_snap::render::render(&marker, 16, 1).unrenderable, 0);

    // A record that is mostly glyph-less is still refused, with the honest count.
    let unreadable = "🚀🔥✅🎉🙏🤖".repeat(6);
    let missing = glyph_less(&unreadable);
    let present = unreadable.chars().filter(|c| !c.is_whitespace()).count();
    assert!(
        missing as f32 > present as f32 * 0.5,
        "the record is mostly glyph-less: {missing} of {present}"
    );
    let mostly = history(|n| if n == 3 { unreadable.clone() } else {
        format!("第{n}步：这条记录可以正常渲染")
    });
    let mostly = mostly.snapshot();
    let policy = SnapCompact::new(SnapConfig::default());
    let error = policy.prepare(&ContextInput {
        base: WindowBase {
            source_window: EntityId::nil(),
            leaf_seq: mostly.last().unwrap().at.seq,
            model_generation: 0,
            policy_epoch: 0,
        },
        items: &mostly, prior_entries: &[], reserved: &VISION, caps: &VISION, used_tokens: used, rollover: false,
    }).unwrap_err();
    assert!(matches!(error, PolicyError::FrameUnreadable(detail)
        if detail.starts_with(&format!("{missing} of {present}"))));
    host.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn snapcompact_renders_frames_and_uninstalls_independently() {
    let (host, registry, snap) = host_with_both().await;
    // Mixed Chinese / English / digits / paths, as real group chat and tool logs are.
    let h = history(|n| format!("第{n}步：修复 crates/shenko-store/src/lib.rs:{n} 的恢复路径，见 #6"));
    let items = h.snapshot();
    let used = items.iter().map(|i| i.tokens).sum();
    assert!(registry.availability(&VISION).iter().all(|(_, a)| *a == Availability::Available));

    let (prepared, _) = registry.prepare(&h, &VISION, used).unwrap();
    assert_eq!(prepared.policy.id, "snapcompact");
    assert!(prepared.cost.window_tokens <= 32768, "fits the image-request envelope");
    assert!(prepared.cost.truncated_chars > 0, "bounded archive records truncation");
    assert!(prepared.cost.vision_tokens_estimate > 0 && prepared.cost.image_bytes > 0);
    assert_eq!(prepared.cost.unrenderable_chars, 0, "every CJK glyph is drawn, none boxed");
    let frame = &prepared.derivatives[0];
    assert_eq!(&frame.bytes[1..4], b"PNG");
    // Every frame is introduced by a pointer back to its raw range.
    let first_image = prepared.entries.iter().position(|e| matches!(e, WindowEntry::Image { .. }));
    assert!(matches!(prepared.entries[first_image.unwrap() - 1], WindowEntry::Pointer { .. }));
    let window = registry.commit(prepared, &h).unwrap();

    // Uninstalling snapcompact leaves budget compact and the committed frames intact.
    snap.dispose().await.unwrap();
    let ids: Vec<_> = registry.installed().into_iter().map(|(m, _)| m.id).collect();
    assert_eq!(ids, vec!["budget-compact".to_string()]);
    assert_eq!(registry.ledger().current().unwrap().derivatives, window.derivatives);
    h.append(ItemKind::User, "after uninstall", 10);
    // Only budget compact is consulted now, and it is judged against the
    // committed frame window: its text-only window would be larger, so it
    // is refused rather than swapped in.
    let refused = registry.prepare(&h, &VISION, used).unwrap_err();
    assert_eq!(refused.attempts().len(), 1);
    assert_eq!(refused.attempts()[0].policy, "budget-compact");
    assert_eq!(refused.attempts()[0].outcome, Err(PolicyError::NoReduction));
    host.stop().await.unwrap();

    // Prefix reuse follows the actual input: identical entries whose PNG bytes
    // differ (2000 vs 1999 output chars) are not reusable, nor is anything
    // built under a previous model/template/encoder generation. The chain and
    // its frames live in a real SQLite store and survive a reopen.
    let raw = h.snapshot();
    let dir = std::env::temp_dir().join(format!("shenko-c20-{}", EntityId::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let (db, cas, scope) = (dir.join("shenko.db"), dir.join("cas"), EntityId::new());
    let store = Arc::new(Store::open(db.clone(), cas.clone()).unwrap());
    let log = Arc::new(StoreWindowLog::new(store.clone(), scope));
    let ledger = WindowLedger::new(log.clone());
    let cut = |chars, source_window, model_generation| {
        let config = SnapConfig { max_tool_output_chars: chars, ..SnapConfig::default() };
        let base = WindowBase {
            source_window,
            leaf_seq: raw.last().unwrap().at.seq,
            model_generation,
            policy_epoch: 0,
        };
        let input =
            ContextInput { base, items: &raw, prior_entries: &[], reserved: &VISION, caps: &VISION, used_tokens: used, rollover: false };
        SnapCompact::new(config).prepare(&input).unwrap()
    };
    let a = ledger.commit(cut(2000, ledger.current().unwrap().id, 0), &h).unwrap();
    let b = cut(1999, a.id, 0);
    assert_eq!(b.entries, a.entries, "same ranges, indices and token counts");
    assert_ne!(b.derivatives, a.derivatives, "different pixels");
    let mut bad = cut(1999, a.id, 0);
    bad.derivatives[0].blake3.clear();
    assert!(ledger.commit(bad, &h).is_err(), "bad derivative hash cannot commit");
    assert_eq!(ledger.current().unwrap().id, a.id, "bad derivative did not move the head");
    let b = ledger.commit(b, &h).unwrap();
    let first_image = b.entries.iter().position(|e| matches!(e, WindowEntry::Image { .. })).unwrap();
    let text_prefix: u32 = b.entries[..first_image].iter().map(WindowEntry::tokens).sum();
    assert_eq!(b.cost.reusable_prefix_tokens, text_prefix);
    ledger.rebind_model(1, "snapshot-rebind").unwrap();
    let durable_rebound = ledger.current().unwrap();
    assert_eq!(durable_rebound.entries, []);
    let c = ledger.commit(cut(1999, durable_rebound.id, 1), &h).unwrap();
    assert_eq!((c.entries == b.entries, c.derivatives == b.derivatives), (true, true));
    assert_eq!(c.cost.reusable_prefix_tokens, 0, "new binding: nothing reusable");

    let mut stale = c.clone();
    stale.id = EntityId::new();
    stale.generation += 1;
    stale.model_generation = 0;
    let mut stale_base = c.base.unwrap();
    stale_base.source_window = c.id;
    stale_base.model_generation = 0;
    stale.base = Some(stale_base);
    assert_eq!(
        log.append(c.id, 0, &stale).unwrap(),
        WindowAppend::ModelGenerationChanged { current: 1 }
    );
    assert_eq!(ledger.current().unwrap().id, c.id, "stale generation did not append");

    let memory = MemoryWindowLog::default();
    memory.rebind_model(1, "snapshot-rebind").unwrap();
    let memory_rebound = memory.head().unwrap();
    let mut stale = memory_rebound.clone();
    stale.id = EntityId::new();
    stale.generation += 1;
    stale.model_generation = 0;
    assert_eq!(
        memory.append(memory_rebound.id, 0, &stale).unwrap(),
        WindowAppend::ModelGenerationChanged { current: 1 }
    );
    drop((ledger, log, store));

    let store = Arc::new(Store::open(db, cas).unwrap());
    let reopened = WindowLedger::new(Arc::new(StoreWindowLog::new(store, scope)));
    let chain = reopened.all().unwrap();
    let ids: Vec<_> = chain.iter().skip(1).map(|w| w.id).collect();
    assert_eq!(ids, vec![a.id, b.id, durable_rebound.id, c.id], "genesis + two cuts + model-rebind root + rebound cut");
    assert_eq!(chain[4], c, "frames and body read back byte-identical");
    let frames: Vec<_> = reopened
        .project(&chain[4], &h)
        .unwrap()
        .into_iter()
        .filter_map(|p| match p {
            Projected::Frame { bytes, .. } => Some(bytes),
            _ => None,
        })
        .collect();
    assert_eq!(frames, c.derivatives.iter().map(|d| Arc::<[u8]>::from(d.bytes.as_slice())).collect::<Vec<_>>());
    assert_eq!(reopened.model_generation().unwrap(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn snapcompact_compacts_unknown_calls_with_recoverable_pointer_note() {
    let history = MemoryHistory::new();
    history.append(ItemKind::System, "system prompt", 100);
    for n in 0..40 {
        history.append(ItemKind::User, format!("step {n}: inspect logs"), 200);
        let status = if n == 10 {
            shenko_context_policy::CallStatus::Unknown
        } else {
            shenko_context_policy::CallStatus::Executed { ok: true }
        };
        history.append(
            ItemKind::ToolCall {
                call_id: format!("c{n}"),
                tool: "send_channel_message".into(),
                args_ref: format!("ledger://call/c{n}"),
                status,
            },
            "dispatch channel message",
            40,
        );
        if n != 10 {
            history.append(
                ItemKind::ToolResult { call_id: format!("c{n}"), status },
                "x".repeat(400),
                120,
            );
        }
    }
    let items = history.snapshot();
    let unknown_seq = items.iter().find_map(|item| match &item.kind {
        ItemKind::ToolCall { call_id, .. } if call_id == "c10" => Some(item.at.seq),
        _ => None,
    }).unwrap();
    let used: u32 = items.iter().map(|i| i.tokens).sum();
    let prepared = SnapCompact::new(SnapConfig::default())
        .prepare(&ContextInput {
            base: WindowBase {
                source_window: EntityId::nil(),
                leaf_seq: items.last().unwrap().at.seq,
                model_generation: 0,
                policy_epoch: 0,
            },
            items: &items, prior_entries: &[],
            reserved: &VISION, caps: &VISION,
            used_tokens: used,
            rollover: false,
        })
        .unwrap();
    assert!(prepared.carried_calls.is_empty(), "Unknown call is not kept verbatim as mandatory");
    assert!(!prepared.entries.iter().any(|e| matches!(e, WindowEntry::Verbatim { at, .. } if at.seq == unknown_seq)));
    let pointer = prepared.entries.iter().find_map(|e| match e {
        WindowEntry::Pointer { note, .. } if note.contains("call_id=c10") => Some(note.as_str()),
        _ => None,
    }).expect("frame pointer carries recoverable Unknown call reference");
    assert!(pointer.contains(&format!("seq={unknown_seq}")) && pointer.contains("status=Unknown"), "{pointer}");
}

#[test]
fn degraded_layout_stops_at_hard_room_but_not_the_selection_target() {
    let registry = PolicyRegistry::new();
    registry.install(Arc::new(SnapCompact::new(SnapConfig::default()))).unwrap();
    let history = history(|n| format!("step {n}"));
    let target = ModelCaps { max_context: 26, ..VISION };
    let error = registry.prepare_candidate(&history, &target, 11_024_693).unwrap_err();
    assert!(matches!(&error.attempts()[0].outcome, Err(PolicyError::OverBudget { limit: 26, .. })));
    let candidate = registry.prepare_candidate_with_target(&history, &VISION, 11_024_693, &target).unwrap();
    assert_eq!(candidate.policy.id, "snapcompact");
    assert!(!candidate.window.derivatives.is_empty());
    assert!(candidate.window.cost.window_tokens > target.max_context);
    assert!(candidate.window.cost.window_tokens <= VISION.image_request_context().unwrap());
}

#[test]
fn sealed_attachment_occurs_only_in_its_archived_record_and_keeps_coverage() {
    use shenko_context_policy::{HistorySource, StoreHistory};
    use shenko_types::store::{RawSession, RawSessionEvent, WriteBatch};
    let dir = std::env::temp_dir().join(format!("snap-images-{}", EntityId::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(dir.join("db"), dir.join("cas")).unwrap());
    let session_id = EntityId::new();
    let mut batch = WriteBatch::new();
    batch.raw_session_upserts.push(RawSession { session_id, agent_id: EntityId::new(),
        started_at: "2026-12-26T00:00:00Z".into(), data: "{}".into() });
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 384, 128);
    encoder.set_color(png::ColorType::Rgb);
    encoder.write_header().unwrap().write_image_data(&[255, 0, 0].repeat(384*128)).unwrap();
    let image = store.seal_web_attachment(&bytes, "red.png", "image/png").unwrap();
    for seq in 0..4 {
        let refs = if seq == 2 { vec![] } else { vec![image.clone()] };
        let data = serde_json::json!({"text":"正文", "inbox_event": {
            "source":shenko_store::web_input::WEB_INPUT_SOURCE, "payload":{"attachment_refs":refs}
        }});
        batch.session_event_upserts.push(RawSessionEvent { event_id: EntityId::new(), session_id,
            seq, event_type: "user".into(), role: "user".into(), data: data.to_string() });
    }
    store.commit(batch).unwrap();
    let history = StoreHistory::new(store.clone(), session_id, Arc::new(|_| 1024));
    let items = history.read_range(0, 3).unwrap();
    let policy = SnapCompact::new(SnapConfig { tail_ratio: 0.001, columns: 56, ..Default::default() });
    let result = policy.prepare(&ContextInput {
        base: WindowBase { source_window: EntityId::nil(), leaf_seq: 3, model_generation: 0, policy_epoch: 0 },
        items: &items, prior_entries: &[], reserved: &VISION, caps: &VISION, used_tokens: 4096, rollover: false,
    }).unwrap();
    assert!(matches!(result.entries.as_slice(), [WindowEntry::Verbatim { at: first, .. },
        WindowEntry::Pointer { from: 1, to: 2, .. }, WindowEntry::Image { from: 1, to: 2, tokens: 60, .. },
        WindowEntry::Verbatim { at: last, .. }] if first.seq == 0 && last.seq == 3));
    let mut decoder = png::Decoder::new(result.derivatives[0].bytes.as_slice());
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size()];
    reader.next_frame(&mut pixels).unwrap();
    let red: Vec<_> = pixels.as_chunks::<3>().0.iter().enumerate().filter_map(|(i,p)| (*p == [255,0,0]).then_some(i)).collect();
    assert_eq!(red.len(), 192*64);
    assert_eq!(red[0], 336*14);
    assert_eq!(red.last(), Some(&(336*(14+63)+191)));
    let rows = pixels.as_chunks::<{ 336 * 3 }>().0;
    assert!(rows[14..28].iter().any(|row| row[198*3..].iter().any(|&v| v < 100)));
    assert!(rows[28..126].iter().all(|row| row[192*3..].iter().all(|&v| v == 255)));
    assert!(pixels[336*126*3..].iter().any(|&v| v < 100));
    drop((items, history, store));
    std::fs::remove_dir_all(dir).unwrap();
}
