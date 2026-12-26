//! 用独立进程测量大历史在策略注册表内的峰值 RSS 与前两次准备的耗时。
use shenko_compact_rollover::{NotesRollover, RolloverConfig};
use shenko_compact_snap::{SnapCompact, SnapConfig};
use shenko_context_policy::{
    ItemKind, MemoryHistory, MemoryNotesJournal, ModelCaps, PolicyError, PolicyRegistry, VisionCaps,
};
use shenko_types::ids::EntityId;
use std::{sync::Arc, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let registry = PolicyRegistry::new();
    registry.install(Arc::new(SnapCompact::new(SnapConfig::default())))?;
    registry.install(Arc::new(NotesRollover::new(
        RolloverConfig::default(),
        Arc::new(MemoryNotesJournal::new(EntityId::new())),
    )))?;
    let history = MemoryHistory::new();
    // 与 #741 对齐主体字节、输入计费与保留成本。原文 token 是合成调用方提供的值。
    for i in 0..192 {
        history.append(
            ItemKind::User,
            "a".repeat(1_000_800),
            57_397 + u32::from(i < 104),
        );
    }
    // notes 保留最近四个单元和一个 28 token 的区间指针，snap 仅保留最后一个单元。
    for tokens in [1452, 1452, 1453, 8] {
        history.append(ItemKind::User, "recent", tokens);
    }
    let room = ModelCaps {
        model_id: String::new(),
        max_context: 4393,
        vision: Some(VisionCaps {
            max_image_context: 4393,
            patch_px: 28,
            max_images_per_request: None,
            video_clip_frames: None,
        }),
    };
    let target = ModelCaps {
        max_context: 26,
        ..room.clone()
    };
    for run in 1..=2 {
        let start = Instant::now();
        let result = registry
            .prepare_candidate_with_target(&history, &room, 11_024_693, &target)
            .map_err(|e| format!("{e:?}"))?;
        let elapsed = start.elapsed();
        assert!(matches!(
            result.attempts[0].outcome,
            Err(PolicyError::OverBudget { limit: 4393, .. })
        ));
        assert!(result.window.derivatives.is_empty());
        assert_eq!(result.window.cost.window_tokens, 4393);
        println!(
            "{run} {elapsed:?} {} {:?}",
            result.policy.id, result.attempts
        );
    }
    Ok(())
}
