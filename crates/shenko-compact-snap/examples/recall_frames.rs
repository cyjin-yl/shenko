//! 让基线与候选读取相同的合成 Store 事件，输出等像素预算的召回测量输入。
use shenko_compact_snap::{SnapCompact, SnapConfig};
use shenko_context_policy::{
    ContextInput, ContextPolicy, HistorySource, ModelCaps, StoreHistory, VisionCaps, WindowBase,
};
use shenko_store::Store;
use shenko_types::{
    ids::EntityId,
    store::{RawSession, RawSessionEvent, WriteBatch},
};
use std::{io::BufRead, path::PathBuf, sync::Arc};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let out = PathBuf::from(args.next().ok_or("缺输出目录")?);
    let columns = args.next().ok_or("缺列数")?.parse()?;
    let rows_per_frame = args.next().ok_or("缺行数")?.parse()?;
    std::fs::create_dir(&out)?;
    let store = Arc::new(Store::open(out.join("cases.db"), out.join("cas"))?);
    let caps = ModelCaps {
        model_id: String::new(),
        max_context: 8192,
        vision: Some(VisionCaps {
            patch_px: 28,
            max_image_context: 8192,
            max_images_per_request: Some(1),
            video_clip_frames: None,
        }),
    };
    let policy = SnapCompact::new(SnapConfig {
        columns,
        rows_per_frame,
        head_tokens: 0,
        tail_ratio: 0.001,
        include_handoff_digest: false,
        ..Default::default()
    });
    for (n, line) in std::io::stdin().lock().lines().enumerate() {
        let input: serde_json::Value = serde_json::from_str(&line?)?;
        let session_id = EntityId::new();
        let mut batch = WriteBatch::new();
        batch.raw_session_upserts.push(RawSession {
            session_id,
            agent_id: EntityId::new(),
            started_at: "2026-12-26T00:00:00Z".into(),
            data: "{}".into(),
        });
        let mut refs = Vec::new();
        if let Some(color) = input.get("rgb") {
            let rgb: [u8; 3] = serde_json::from_value(color.clone())?;
            let mut tile = Vec::new();
            let mut encoder = png::Encoder::new(&mut tile, 168, 84);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()?
                .write_image_data(&rgb.repeat(168 * 84))?;
            refs.push(store.seal_web_attachment(&tile, "sample.png", "image/png")?);
        }
        for (seq, text) in input["events"]
            .as_array()
            .ok_or("缺历史")?
            .iter()
            .enumerate()
        {
            let mut data = serde_json::json!({"text": text});
            if seq == 0 && !refs.is_empty() {
                data["inbox_event"] = serde_json::json!({"source":shenko_store::web_input::WEB_INPUT_SOURCE,
                    "payload":{"attachment_refs": refs}});
            }
            batch.session_event_upserts.push(RawSessionEvent {
                event_id: EntityId::new(),
                session_id,
                seq: seq as i64,
                event_type: "user".into(),
                role: "user".into(),
                data: data.to_string(),
            });
        }
        store.commit(batch)?;
        let history = StoreHistory::new(store.clone(), session_id, Arc::new(|_| 1024));
        let items = history.read_range(0, u64::MAX)?;
        let window = policy.prepare(&ContextInput {
            base: WindowBase {
                source_window: EntityId::nil(),
                leaf_seq: items.last().ok_or("空历史")?.at.seq,
                model_generation: 0,
                policy_epoch: 0,
            },
            items: &items, prior_entries: &[],
            reserved: &caps,
            caps: &caps,
            used_tokens: 4096,
            rollover: false,
        })?;
        assert_eq!(window.derivatives.len(), 1);
        // 仅补白到相同的 24×16 个 28px patch，不插值、不缩放、不改变原有像素值。
        let mut reader = png::Decoder::new(window.derivatives[0].bytes.as_slice()).read_info()?;
        let info = reader.info();
        assert_eq!(info.width, 672);
        assert!(info.height <= 448);
        let mut encoder = png::Encoder::new(
            std::fs::File::create(out.join(format!("{n}.png")))?,
            672,
            448,
        );
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_color(info.color_type);
        if let Some(ref palette) = info.palette {
            encoder.set_palette(palette.to_vec());
        }
        let mut pixels = vec![if info.palette.is_some() { 0 } else { 255 }; 672 * 448];
        reader.next_frame(&mut pixels)?;
        encoder.write_header()?.write_image_data(&pixels)?;
    }
    Ok(())
}
