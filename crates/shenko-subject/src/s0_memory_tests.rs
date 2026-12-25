//! Peak allocation of one S0 seal over a production-shaped history: 447 raw
//! messages, a 5-image request limit and image attachments throughout. The
//! sealed plan names its five images; the seal still holds their bytes.
use super::{admit_web_event, fixture, message, state};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, Ordering};

/// Counts only allocations made on a thread that opted in, so parallel tests
/// in this binary cannot disturb the measured peak.
struct ThreadPeak;
thread_local! { static TRACK: Cell<bool> = const { Cell::new(false) }; }
static LIVE: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);

fn tracked() -> bool {
    TRACK.try_with(Cell::get).unwrap_or(false)
}

unsafe impl GlobalAlloc for ThreadPeak {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() && tracked() {
            let size = layout.size() as isize;
            PEAK.fetch_max(
                LIVE.fetch_add(size, Ordering::Relaxed) + size,
                Ordering::Relaxed,
            );
        }
        pointer
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        if tracked() {
            LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        }
        unsafe { System.dealloc(pointer, layout) }
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(pointer, layout, size) };
        if !moved.is_null() && tracked() {
            let delta = size as isize - layout.size() as isize;
            PEAK.fetch_max(
                LIVE.fetch_add(delta, Ordering::Relaxed) + delta,
                Ordering::Relaxed,
            );
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: ThreadPeak = ThreadPeak;

fn peak_of<T>(work: impl FnOnce() -> T) -> (T, usize) {
    LIVE.store(0, Ordering::Relaxed);
    PEAK.store(0, Ordering::Relaxed);
    TRACK.with(|track| track.set(true));
    let value = work();
    TRACK.with(|track| track.set(false));
    (value, PEAK.load(Ordering::Relaxed).max(0) as usize)
}

fn noise_png(side: u32, mut seed: u32) -> Vec<u8> {
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, side, side);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let pixels: Vec<u8> = (0..side * side * 4)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 24) as u8
        })
        .collect();
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&pixels)
        .unwrap();
    png
}

#[test]
fn s0_seal_and_web_selection_stay_linear_in_an_image_bearing_plan() {
    let (_dir, store, agent) = fixture();
    let (offline, handle) = shenko_broker::broker::Broker::offline().unwrap();
    let binding = handle.binding().clone();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(shenko_broker::request::ProviderCapabilities {
            binding,
            // 放行门只看到按安全系数折算后的输入预算；通告值按余量放大后，
            // 折算结果仍是这里原本假设的 171808 输入预算。
            max_context_tokens: Some(super::advertised_for(171_808, 8192)),
            vision: Some(shenko_broker::request::ProviderVisionCaps {
                max_image_context: 180_000,
                patch_px: 28,
                max_images_per_request: Some(5),
                video_clip_frames: None,
            }),
        }));
    subject.max_tokens = Some(8192);
    for index in 0..447_u32 {
        let text = format!("#{index} {}", "history 历史 ".repeat(80));
        let role = if index % 2 == 0 { "user" } else { "assistant" };
        let mut data = serde_json::json!({"v": 1, "text": text});
        if index % 8 == 0 {
            let image = store
                .seal_web_attachment(&noise_png(300, index + 1), "image.png", "image/png")
                .unwrap();
            let mut event = message(&text);
            event.payload["attachment_refs"] = serde_json::json!([image]);
            data["inbox_event"] = serde_json::to_value(&event).unwrap();
        }
        store
            .append_subject_raw_fact(
                &subject.head,
                shenko_types::ids::EntityId::new(),
                role,
                &data,
            )
            .unwrap();
    }
    let fresh = message("fresh");
    admit_web_event(&store, agent, "fresh-submission", &fresh);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let seq = subject.step.step_no;
    let (sealed, seal_peak) = peak_of(|| {
        runtime.block_on(super::execute_step(
            seq,
            std::slice::from_ref(&fresh),
            &mut subject,
            &cancel,
        ))
    });
    sealed.unwrap();
    assert_eq!(
        subject.step.state,
        shenko_types::subject::SubjectStepState::Preparing
    );
    let seal = subject.step.input_plan_ref.clone().expect("S0 sealed");
    let (selected, selection_peak) =
        peak_of(|| store.web_input_selected_step(agent, fresh.event_id));
    assert_eq!(selected.unwrap(), Some(subject.step.step_id));
    let bytes = store.cas.read_object(&seal.digest).unwrap();
    let whole: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let images = whole["payload"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["parts"].as_array().unwrap())
        .filter(|part| part["type"] == "image")
        .count();
    assert_eq!(images, 5, "the sealed plan is image-bearing");
    let paths = ["step_id", "context/source", "payload/max_tokens", "events"];
    let selected = shenko_store::sealed_json::select_fields(&bytes, &paths).unwrap();
    for path in paths {
        let pointer = format!("/{path}");
        assert_eq!(
            selected.pointer(&pointer),
            whole.pointer(&pointer),
            "{pointer}"
        );
    }
    assert!(
        selected.pointer("/payload/messages").is_none()
            && selected.pointer("/context/capabilities").is_none()
    );
    // The plan names its pictures; written out they made it 7.0 MB.
    assert!(seal.bytes < 1_000_000, "a {} byte plan", seal.bytes);
    // Before field selection the S0 commit and the first web selection read
    // each built a ~12x DOM of the plan (94.7 MB and 92.2 MB for 7.0 MB).
    eprintln!(
        "S0 seal peak {seal_peak}, web selection peak {selection_peak}, plan {}",
        seal.bytes
    );
    assert!(
        seal_peak < 32 << 20,
        "S0 seal peak {seal_peak} for a {} byte plan",
        seal.bytes
    );
    assert!(
        selection_peak < 2 * seal.bytes as usize,
        "web selection peak {selection_peak} for a {} byte plan",
        seal.bytes
    );
    drop(offline);
}
