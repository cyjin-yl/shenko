//! Scoped native consumer: original upload -> staged history -> S0 -> wire.
//! Loopback protocol fixtures establish mechanism, never model efficacy.
use super::{admit_web_event, fixture, message, state};
use crate::context_projection::prepare_context;
use base64::Engine as _;
use shenko_broker::{broker::Broker, provider::AnthropicProvider, request::*};
use shenko_types::{ids::*, object::Digest};
use std::sync::Arc;

fn png_bytes() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, 29, 15);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&vec![91; 29 * 15 * 4]).unwrap();
    }
    bytes
}

fn caps(binding: ProviderBinding) -> ProviderCapabilities {
    ProviderCapabilities {
        binding,
        max_context_tokens: Some(32768),
        vision: Some(ProviderVisionCaps {
            max_image_context: 32768,
            patch_px: 14,
            max_images_per_request: None,
            video_clip_frames: None,
        }),
    }
}

fn image_count(payload: &InferencePayload) -> usize {
    payload
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter(|part| part.is_visual())
        .count()
}

fn retained_original(store: &shenko_store::Store, digest: &Digest) {
    // Main's canonical read-only inventory verifies this original's committed
    // reference and bytes. It does not establish a GC exclusion/deletion epoch.
    let snapshot = store
        .retained_object_snapshot(shenko_store::RetentionLimits::default())
        .unwrap();
    assert!(
        snapshot
            .references
            .iter()
            .any(|reference| &reference.digest == digest),
        "durable input must still reference the original attachment"
    );
    assert!(
        snapshot.verified_objects.contains(digest),
        "the original attachment must remain byte-verified"
    );
    assert!(!snapshot.external_or_absent_digests.contains(digest));
}

/// The request with its pictures written out, as it was before it was sealed.
fn written_out(payload: &InferencePayload) -> serde_json::Value {
    let mut payload = payload.clone();
    for (_, pictures) in payload.messages.iter_mut().flat_map(|message| &mut message.parts)
        .filter_map(InferencePart::pictures_mut)
    {
        for picture in pictures { *picture = picture.shared().into(); }
    }
    serde_json::to_value(&payload).unwrap()
}

#[tokio::test]
async fn subject_attachment_png_original_survives_staging_reopen_seal_and_wire() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let provider = AnthropicProvider::with_endpoint("offline-fixture".into(), endpoint, "fixture");
    let binding = provider.binding();
    let (_broker, handle) = Broker::with_anthropic_provider(provider.clone(), 1).unwrap();
    let (dir, store, agent) = fixture();
    let original = png_bytes();
    let attachment = store
        .seal_web_attachment(&original, "original.png", "image/png")
        .unwrap();
    let mut event = message("保留原始附件及重复引用");
    event.payload["attachment_refs"] = serde_json::json!([attachment, attachment]);
    admit_web_event(&store, agent, "png-original", &event);
    retained_original(&store, &attachment.digest);
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(caps(binding.clone())));
    subject.max_tokens = Some(64);
    let prepared = prepare_context(&mut subject, &[event.clone()])
        .unwrap()
        .unwrap();
    assert_eq!(
        image_count(&prepared.payload),
        1,
        "same digest has one actual image input"
    );
    assert_eq!(
        prepared
            .context
            .payload_layout
            .as_ref()
            .unwrap()
            .vision_tokens,
        6
    );
    assert_eq!(
        prepared.context.estimated_input_tokens,
        crate::context_projection::estimate_payload_tokens(&prepared.payload, 6)
    );
    let before = serde_json::to_value(&prepared.payload).unwrap();
    assert_eq!(
        store
            .web_input_selected_step(agent, event.event_id)
            .unwrap(),
        None
    );
    retained_original(&store, &attachment.digest);
    drop((prepared, subject, store, _broker));

    let store = Arc::new(shenko_store::Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let (_broker, handle) = Broker::with_anthropic_provider(provider.clone(), 1).unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(caps(binding.clone())));
    subject.max_tokens = Some(64);
    let replay = prepare_context(&mut subject, &[]).unwrap().unwrap();
    assert_eq!(serde_json::to_value(&replay.payload).unwrap(), before);
    assert_eq!(replay.events, vec![event.clone()]);
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    super::execute_step(subject.step.step_no, &[], &mut subject, &cancel)
        .await
        .unwrap();
    let frozen = super::super::frozen_input(&store, &subject.step).unwrap();
    assert_eq!(written_out(&frozen.payload), before);
    assert_eq!(frozen.provider_binding.as_ref(), Some(&binding));
    assert_eq!(
        frozen.context.capabilities.as_ref().unwrap().binding,
        binding
    );
    assert_eq!(
        store
            .web_input_selected_step(agent, event.event_id)
            .unwrap(),
        Some(subject.step.step_id)
    );
    let seal = subject.step.input_plan_ref.clone().unwrap();
    let frozen_bytes = store.cas.read_object(&seal.digest).unwrap();
    retained_original(&store, &attachment.digest);
    drop((frozen, subject, store, _broker));

    let store = Arc::new(shenko_store::Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let (_, step) = store.load_subject(agent).unwrap();
    let frozen = super::super::frozen_input(&store, &step).unwrap();
    assert_eq!(store.cas.read_object(&seal.digest).unwrap(), frozen_bytes);
    assert_eq!(written_out(&frozen.payload), before);
    retained_original(&store, &attachment.digest);
    // The plan names the picture. One that writes it out, as plans did before,
    // still reads, and its request keeps the digest it was admitted under.
    let mut plan: serde_json::Value = serde_json::from_slice(&frozen_bytes).unwrap();
    assert!(frozen_bytes.windows(71).any(|part| part == attachment.digest.0.as_bytes()));
    assert_eq!(plan["schema_version"], 19);
    plan["payload"] = before.clone();
    let reread = |plan: &serde_json::Value| {
        let major = plan["schema_version"].as_u64().unwrap() as u32;
        let mut step = step.clone();
        step.input_plan_ref = Some(store.cas.seal_object(&serde_json::to_vec(plan).unwrap(),
            "application/json", "input_plans", "subject_step_input", major).unwrap().object);
        super::super::frozen_input(&store, &step)
    };
    assert!(reread(&plan).is_err(), "a plan of the new schema that writes a picture out");
    plan["schema_version"] = 17.into();
    assert_eq!(serde_json::to_value(&reread(&plan).unwrap().payload).unwrap(), before);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        let (start, length) = loop {
            let mut chunk = [0; 4096];
            let read = socket.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0);
            bytes.extend_from_slice(&chunk[..read]);
            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let headers = std::str::from_utf8(&bytes[..end]).unwrap();
                let length: usize = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap();
                if bytes.len() >= end + 4 + length {
                    break (end + 4, length);
                }
            }
        };
        let body: serde_json::Value =
            serde_json::from_slice(&bytes[start..start + length]).unwrap();
        let raw = r#"{"content":[{"type":"text","text":"fixture"}],"stop_reason":"end_turn"}"#;
        socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{raw}", raw.len()).as_bytes()).await.unwrap();
        body
    });
    let (result_tx, _result_rx) = tokio::sync::oneshot::channel();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        provider.complete(&InferenceRequest {
            request_id: frozen.request_id,
            agent_id: agent,
            conversation_id: EntityId(step.branch_id.0),
            provider_binding: binding,
            priority: InferencePriority::Subject,
            epoch: step.controller_epoch,
            payload: frozen.payload,
            result_tx,
        }),
    )
    .await
    .unwrap()
    .unwrap();
    let body = tokio::time::timeout(std::time::Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
    let submitted_at = event
        .created_at
        .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
    let messages = body["messages"].as_array().unwrap();
    assert!(messages.iter().any(
        |message| {
            message["content"].as_array().is_some_and(|parts| {
                parts.iter().any(|part| {
                    part["text"].as_str().is_some_and(|text| {
                        text.contains(&format!("[网页提交时间 {submitted_at}]"))
                            && text.contains(&event.event_id.to_string())
                    })
                })
            })
        }
    ));
    let images: Vec<_> = messages
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|part| part["type"] == "image")
        .collect();
    assert_eq!(images.len(), 1);
    assert_eq!(images[0]["source"]["media_type"], "image/png");
    let wire = base64::engine::general_purpose::STANDARD
        .decode(images[0]["source"]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(wire, original);
    assert_eq!(Digest::blake3(&wire), attachment.digest);
}

#[test]
fn subject_attachment_unknown_nonvision_unvalidated_and_other_ingress_stay_text() {
    let (_dir, store, agent) = fixture();
    let (_broker, handle) = Broker::offline().unwrap();
    let binding = handle.binding().clone();
    let valid = store
        .seal_web_attachment(&png_bytes(), "valid.png", "image/png")
        .unwrap();
    let bad = store
        .seal_web_attachment(b"not a raster", "bad.png", "image/png")
        .unwrap();
    let jpeg = store
        .seal_web_attachment(b"declared jpeg", "photo.jpg", "image/jpeg")
        .unwrap();
    let mut event = message("附件事实");
    event.payload["attachment_refs"] = serde_json::json!([valid, bad, jpeg]);
    let mut subject = state(store.clone(), agent).unwrap().with_broker(handle);
    subject.max_tokens = Some(64);
    for capabilities in [
        None,
        Some(ProviderCapabilities {
            vision: None,
            ..caps(binding.clone())
        }),
        Some(ProviderCapabilities {
            vision: Some(ProviderVisionCaps {
                patch_px: 0,
                max_image_context: 32768,
                max_images_per_request: None,
                video_clip_frames: None,
            }),
            ..caps(binding.clone())
        }),
    ] {
        subject.model_capabilities = capabilities.map(Arc::new);
        let prepared = prepare_context(&mut subject, &[event.clone()])
            .unwrap()
            .unwrap();
        assert_eq!(image_count(&prepared.payload), 0);
        assert_eq!(prepared.context.payload_layout.unwrap().vision_tokens, 0);
        assert!(
            serde_json::to_string(&prepared.payload)
                .unwrap()
                .contains("看不到画面")
        );
    }
    subject.model_capabilities = Some(Arc::new(caps(binding)));
    let prepared = prepare_context(&mut subject, &[event.clone()])
        .unwrap()
        .unwrap();
    assert_eq!(image_count(&prepared.payload), 1);
    let rendered = serde_json::to_string(&prepared.payload).unwrap();
    assert!(rendered.contains("未通过有界静态栅格解码验证"));
    assert!(rendered.contains("未经当前 PNG 验证路径验证"));
    let ordinary = shenko_types::inbox::InboxEvent {
        source: "other".into(),
        ..event
    };
    let (_other_dir, other_store, other_agent) = fixture();
    let (_broker, handle) = Broker::offline().unwrap();
    let capabilities = caps(handle.binding().clone());
    let mut other = state(other_store, other_agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities));
    other.max_tokens = Some(64);
    assert_eq!(
        image_count(
            &prepare_context(&mut other, &[ordinary])
                .unwrap()
                .unwrap()
                .payload
        ),
        0
    );
}

#[tokio::test]
async fn remote_profile_does_not_inherit_local_limits_or_receive_originals() -> anyhow::Result<()> {
    use shenko_broker::{ProbeScope, compat::OpenAiCompletionsCompat, local_provider::LocalModelProvider};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    if std::env::var_os("SHENKO_TEST_PROFILE_ISOLATED").is_none() {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("SHENKO_TEST_PROFILE_ISOLATED", "1")
            .env("SHENKO_LOCAL_MODEL_URL", "http://127.0.0.1:1")
            .env("SHENKO_LOCAL_MODEL", "shared-name")
            .env("SHENKO_LOCAL_MODEL_MAX_CONTEXT_TOKENS", "220000")
            .env("SHENKO_LOCAL_MODEL_VISION_PATCH_PX", "14")
            .env("SHENKO_LOCAL_MODEL_VISION_MAX_IMAGE_CONTEXT", "65536")
            .status()?;
        anyhow::ensure!(status.success(), "isolated profile test failed");
        return Ok(());
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let provider = LocalModelProvider::new(format!("http://{}", listener.local_addr()?), "shared-name".into())
        .with_compat(OpenAiCompletionsCompat::vllm());
    let (broker, handle) = Broker::with_local_provider(provider, 1)?;
    let server = tokio::spawn(async move {
        let (mut probe, _) = listener.accept().await?;
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") { headers.push(probe.read_u8().await?); }
        assert!(headers.starts_with(b"GET /v1/models "));
        let body = r#"{"data":[{"id":"shared-name","max_model_len":262144}]}"#;
        probe.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
        let (mut request, _) = listener.accept().await?;
        let wire = super::request_recovery_tests::read_wire(&mut request).await;
        let body = super::chat_body("ok", &[]);
        request.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
        anyhow::Ok(wire)
    });
    let caps = handle.probe_binding(ProbeScope::ModelMetadata).await?.capabilities.unwrap();
    assert!(matches!(caps.binding, ProviderBinding::Profile { .. }));
    assert_eq!(caps.max_context_tokens, Some(262_144));
    assert_eq!(caps.vision, None);
    let worker = tokio::spawn(broker.run());
    let (_dir, store, agent) = fixture();
    let original = png_bytes();
    let attachment = store.seal_web_attachment(&original, "local.png", "image/png")?;
    let mut event = message("attachment description");
    event.payload["attachment_refs"] = serde_json::json!([attachment]);
    admit_web_event(&store, agent, "remote-profile", &event);
    let mut subject = state(store, agent)?.with_broker(handle).with_model_capabilities(Some(caps));
    super::execute_step(1, &[event], &mut subject, &tokio_util::sync::CancellationToken::new()).await?;
    let wire = server.await??.to_string();
    assert!(wire.contains("attachment description") && wire.contains("local.png"));
    assert!(!wire.contains("image_url") && !wire.contains(&base64::engine::general_purpose::STANDARD.encode(original)));
    worker.abort();
    Ok(())
}

#[test]
fn subject_attachment_image_budget_and_exact_provider_binding_reject_before_seal() {
    let (_dir, store, agent) = fixture();
    let (_broker, handle) = Broker::offline().unwrap();
    let binding = handle.binding().clone();
    let attachment = store
        .seal_web_attachment(&png_bytes(), "budget.png", "image/png")
        .unwrap();
    let mut event = message("图像预算");
    event.payload["attachment_refs"] = serde_json::json!([attachment]);
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(caps(binding.clone())));
    subject.max_tokens = Some(64);
    let prepared = prepare_context(&mut subject, &[event.clone()])
        .unwrap()
        .unwrap();
    let charge = prepared.context.budget_input_tokens.unwrap();
    subject.model_capabilities = Some(Arc::new(ProviderCapabilities {
        vision: Some(ProviderVisionCaps {
            max_image_context: charge + 63,
            patch_px: 14,
            max_images_per_request: None,
            video_clip_frames: None,
        }),
        ..caps(binding)
    }));
    // The image alone exceeds the narrowed image budget: fresh material is
    // immutable (it sits outside every policy window), so the gate recovers
    // by omitting the over-budget image and reprojecting instead of
    // deadlocking with a permanent `no dispatch`. The before-seal guarantee
    // is unchanged: nothing is sealed or disposed by preparation.
    let recovered = prepare_context(&mut subject, &[event.clone()])
        .expect("an image over the narrowed image budget must recover by omission")
        .expect("the reduced fresh material must fit the admitted context");
    assert_eq!(
        image_count(&recovered.payload),
        0,
        "the over-budget image must be omitted from the recovered payload"
    );
    assert!(
        store
            .load_subject(agent)
            .unwrap()
            .1
            .input_plan_ref
            .is_none()
    );
    assert!(
        store
            .web_input_selected_step(agent, event.event_id)
            .unwrap()
            .is_none()
    );
    let mut mismatched = (*subject.model_capabilities.as_ref().unwrap().as_ref()).clone();
    mismatched.binding = ProviderBinding::Stub { codec: 12345 };
    subject.model_capabilities = Some(Arc::new(mismatched));
    assert!(prepare_context(&mut subject, &[event]).is_err());
}

fn chunk(output: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    output.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
    output.extend_from_slice(kind);
    output.extend_from_slice(data);
    let mut crc = crc32fast::Hasher::new();
    crc.update(kind);
    crc.update(data);
    output.extend_from_slice(&crc.finalize().to_be_bytes());
}

#[test]
fn subject_attachment_excess_idat_is_rejected_under_parent_process_deadline() {
    use std::io::Write as _;
    // Valid chunk CRCs, tiny declared raster (five filtered bytes), but a
    // compressed stream expanding beyond the entire attachment memory bound.
    let mut compressed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    let block = [0; 8192];
    for _ in 0..(65 * 1024 * 1024 / block.len()) {
        compressed.write_all(&block).unwrap();
    }
    let compressed = compressed.finish().unwrap();
    let mut bomb = b"\x89PNG\r\n\x1a\n".to_vec();
    let header = [0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0];
    chunk(&mut bomb, b"IHDR", &header);
    chunk(&mut bomb, b"IDAT", &compressed);
    chunk(&mut bomb, b"IEND", &[]);
    // Parent owns the process deadline, termination and reap evidence. An
    // in-process spawn_blocking timeout cannot establish those guarantees.
    let (_dir, store, agent) = fixture();
    let (_broker, handle) = Broker::offline().unwrap();
    let capabilities = caps(handle.binding().clone());
    let attachment = store
        .seal_web_attachment(&bomb, "excess.png", "image/png")
        .unwrap();
    let mut event = message("过量压缩数据");
    event.payload["attachment_refs"] = serde_json::json!([attachment]);
    let mut subject = state(store, agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities));
    subject.max_tokens = Some(64);
    let prepared = prepare_context(&mut subject, &[event]).unwrap().unwrap();
    assert_eq!(image_count(&prepared.payload), 0);
    assert!(
        serde_json::to_string(&prepared.payload)
            .unwrap()
            .contains("未通过有界静态栅格解码验证")
    );
}

#[test]
fn subject_attachment_iend_and_ancillary_checksums_are_strict() {
    let (_dir, store, agent) = fixture();
    let (_broker, handle) = Broker::offline().unwrap();
    let capabilities = caps(handle.binding().clone());
    let valid = png_bytes();
    let mut corrupt = valid.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    let truncated = valid[..valid.len() - 2].to_vec();
    let iend = valid.len() - 12;
    let mut ancillary = valid[..iend].to_vec();
    chunk(
        &mut ancillary,
        b"tEXt",
        b"note\0post-IDAT ancillary control",
    );
    let mut corrupt_ancillary = ancillary.clone();
    *corrupt_ancillary.last_mut().unwrap() ^= 1;
    ancillary.extend_from_slice(&valid[iend..]);
    corrupt_ancillary.extend_from_slice(&valid[iend..]);
    let references: Vec<_> = [corrupt, truncated, ancillary, corrupt_ancillary]
        .into_iter()
        .enumerate()
        .map(|(index, bytes)| {
            store
                .seal_web_attachment(&bytes, &format!("checksum-{index}.png"), "image/png")
                .unwrap()
        })
        .collect();
    let mut event = message("完整结束块验证");
    event.payload["attachment_refs"] = serde_json::to_value(references).unwrap();
    let mut subject = state(store, agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities));
    subject.max_tokens = Some(64);
    let prepared = prepare_context(&mut subject, &[event]).unwrap().unwrap();
    assert_eq!(
        image_count(&prepared.payload),
        1,
        "valid ancillary control admits; bad critical/ancillary CRCs stay text"
    );
    assert_eq!(prepared.context.payload_layout.unwrap().vision_tokens, 6);
    assert_eq!(
        serde_json::to_string(&prepared.payload)
            .unwrap()
            .matches("未通过有界静态栅格解码验证")
            .count(),
        3
    );
}

#[tokio::test]
async fn subject_attachment_plain_history_survives_with_typed_png_but_malformed_envelopes_fail() {
    let (dir, store, agent) = fixture();
    let (_broker, handle) = Broker::offline().unwrap();
    let capabilities = caps(handle.binding().clone());
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities));
    subject.max_tokens = Some(64);
    let attachment = store
        .seal_web_attachment(&png_bytes(), "alongside.png", "image/png")
        .unwrap();
    let mut event = message("普通历史与图片同时保留");
    event.payload["attachment_refs"] = serde_json::json!([attachment]);
    prepare_context(&mut subject, &[event]).unwrap().unwrap();

    let scope = EntityId(subject.head.branch_id.0);
    let mut batch = shenko_types::store::WriteBatch::new();
    let seq = store
        .session_leaf_seq(scope)
        .unwrap()
        .map_or(0, |seq| seq + 1);
    batch
        .session_event_upserts
        .push(shenko_types::store::RawSessionEvent {
            event_id: EntityId::new(),
            session_id: scope,
            seq,
            event_type: "user".into(),
            role: "user".into(),
            data: "ordinary non-JSON original user history".into(),
        });
    store.commit(batch).unwrap();
    let prepared = prepare_context(&mut subject, &[]).unwrap().unwrap();
    assert_eq!(image_count(&prepared.payload), 1);
    assert!(
        serde_json::to_string(&prepared.payload)
            .unwrap()
            .contains("ordinary non-JSON original user history")
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    super::execute_step(subject.step.step_no, &[], &mut subject, &cancel)
        .await
        .unwrap();
    let sealed = super::super::frozen_input(&store, &subject.step).unwrap();
    assert_eq!(image_count(&sealed.payload), 1);
    assert!(
        serde_json::to_string(&sealed.payload)
            .unwrap()
            .contains("ordinary non-JSON original user history")
    );
    drop((prepared, sealed, subject, store, _broker));
    let reopened = shenko_store::Store::open(dir.join("store.db"), dir.join("cas")).unwrap();
    let (_, step) = reopened.load_subject(agent).unwrap();
    let recovered = super::super::frozen_input(&reopened, &step).unwrap();
    assert_eq!(image_count(&recovered.payload), 1);
    assert!(
        serde_json::to_string(&recovered.payload)
            .unwrap()
            .contains("ordinary non-JSON original user history")
    );
    // Once a JSON inbox envelope exists, malformed fields remain errors.
    let (_other_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    store
        .append_subject_raw_fact(
            &subject.head,
            EntityId::new(),
            "user",
            &serde_json::json!({
                "v": 1, "text": "malformed typed envelope", "inbox_event": { "source": "web_ui" }
            }),
        )
        .unwrap();
    assert!(prepare_context(&mut subject, &[]).is_err());
}

#[test]
fn subject_attachment_negative_cache_keeps_repeated_length_and_typed_array_strictness() {
    for vision in [false, true] {
        let (_dir, store, agent) = fixture();
        let (_broker, handle) = Broker::offline().unwrap();
        let mut capabilities = caps(handle.binding().clone());
        if !vision {
            capabilities.vision = None;
        }
        let bad = store
            .seal_web_attachment(b"invalid PNG", "invalid.png", "image/png")
            .unwrap();
        let conflicting = shenko_store::web_attachment::WebAttachment {
            bytes: bad.bytes + 1,
            ..bad.clone()
        };
        let mut event = message("重复无效 PNG 的长度必须一致");
        event.payload["attachment_refs"] = serde_json::json!([bad, conflicting]);
        let mut subject = state(store, agent)
            .unwrap()
            .with_broker(handle)
            .with_model_capabilities(Some(capabilities));
        subject.max_tokens = Some(64);
        let error = prepare_context(&mut subject, &[event])
            .err()
            .expect("conflicting repeated length must reject even after failed decode");
        assert!(error.to_string().contains("conflicting admitted length"));
    }
    let (_dir, store, agent) = fixture();
    let mut subject = state(store, agent).unwrap();
    let mut event = message("typed array required");
    event.payload["attachment_refs"] = serde_json::json!("not an array");
    assert!(prepare_context(&mut subject, &[event]).is_err());
}

fn assert_first_cas_length_and_existence(vision: bool, media_type: &str) {
    for missing in [false, true] {
        let (_dir, store, agent) = fixture();
        let (_broker, handle) = Broker::offline().unwrap();
        let mut capabilities = caps(handle.binding().clone());
        if !vision {
            capabilities.vision = None;
        }
        let attachment = if missing {
            shenko_store::web_attachment::WebAttachment {
                digest: Digest::blake3(b"original never sealed"),
                name: "missing.png".into(),
                media_type: media_type.into(),
                bytes: 21,
            }
        } else {
            let mut reference = store
                .seal_web_attachment(&png_bytes(), "wrong-length.png", media_type)
                .unwrap();
            reference.bytes += 1;
            reference.media_type = media_type.into();
            reference
        };
        let mut event = message("一致但错误的声明不能成为已验证身份");
        event.payload["attachment_refs"] = serde_json::json!([attachment, attachment]);
        let mut subject = state(store, agent)
            .unwrap()
            .with_broker(handle)
            .with_model_capabilities(Some(capabilities));
        subject.max_tokens = Some(64);
        let error = prepare_context(&mut subject, &[event])
            .err()
            .expect("the first alias must match existing CAS length before any fallback");
        assert!(
            error
                .to_string()
                .contains("original missing or differs from admitted length")
        );
        assert!(subject.step.input_plan_ref.is_none());
    }
}

#[test]
fn subject_attachment_first_cas_length_and_existence_precede_every_image_fallback_vision_disabled_png()
 {
    assert_first_cas_length_and_existence(false, "image/png");
}

#[test]
fn subject_attachment_first_cas_length_and_existence_precede_every_image_fallback_vision_disabled_jpeg()
 {
    assert_first_cas_length_and_existence(false, "image/jpeg");
}

#[test]
fn subject_attachment_first_cas_length_and_existence_precede_every_image_fallback_vision_enabled_png()
 {
    assert_first_cas_length_and_existence(true, "image/png");
}

#[test]
fn subject_attachment_first_cas_length_and_existence_precede_every_image_fallback_vision_enabled_jpeg()
 {
    assert_first_cas_length_and_existence(true, "image/jpeg");
}

fn png_bytes_with_seed(seed: u8) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, 29, 15);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&vec![seed; 29 * 15 * 4]).unwrap();
    }
    bytes
}

#[test]
fn subject_attachment_max_images_per_request_keeps_newest_and_replaces_older_with_notice() {
    let (_dir, store, agent) = fixture();
    let (_broker, handle) = Broker::offline().unwrap();
    let mut pngs = Vec::new();
    let mut events = Vec::new();
    for idx in 0_u8..7 {
        let bytes = png_bytes_with_seed(10 + idx);
        let attachment = store
            .seal_web_attachment(&bytes, &format!("img-{idx}.png"), "image/png")
            .unwrap();
        let mut event = message(&format!("第 {idx} 张图片"));
        event.payload["attachment_refs"] = serde_json::json!([attachment]);
        admit_web_event(&store, agent, &format!("img-cap-{idx}"), &event);
        pngs.push(bytes);
        events.push(event);
    }

    let mut capped_caps = caps(handle.binding().clone());
    capped_caps.vision.as_mut().unwrap().max_images_per_request = Some(5);
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle.clone())
        .with_model_capabilities(Some(capped_caps));
    subject.max_tokens = Some(64);
    let prepared = prepare_context(&mut subject, &events).unwrap().unwrap();
    assert_eq!(
        image_count(&prepared.payload),
        5,
        "cap must retain newest 5 images"
    );
    let retained_images: Vec<Vec<u8>> = prepared
        .payload
        .messages
        .iter()
        .flat_map(|m| &m.parts)
        .filter_map(|p| match p {
            InferencePart::Image { bytes, .. } => Some(bytes.to_vec()),
            _ => None,
        })
        .collect();
    assert_eq!(
        retained_images,
        pngs[2..7],
        "oldest 2 images must be omitted, newest 5 kept"
    );
    let expected_notice = "[历史图片未内联] 目标推理引擎单次请求最多允许 5 张图片，本轮已保留最新 5 张，共省略较早的 2 张图片以防超限报错；原始附件摘要见相邻文字标注；这些较早的图片本轮看不到。";
    let notice_hits = prepared
        .payload
        .messages
        .iter()
        .flat_map(|m| &m.parts)
        .filter(|p| matches!(p, InferencePart::Text { text } if text == expected_notice))
        .count();
    assert_eq!(
        notice_hits, 2,
        "each omitted older image must be replaced with the exact notice"
    );
    assert_eq!(
        prepared
            .context
            .payload_layout
            .as_ref()
            .unwrap()
            .vision_tokens,
        5 * 6,
        "omitted images must be subtracted from frozen vision_tokens"
    );
    assert_eq!(
        prepared.context.estimated_input_tokens,
        crate::context_projection::estimate_payload_tokens(&prepared.payload, 5 * 6)
    );

    // Unlimited (`None`) retains all 7 images with full vision token accounting.
    let unlimited_caps = caps(handle.binding().clone());
    let mut subject_unbounded = state(store, agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(unlimited_caps));
    subject_unbounded.max_tokens = Some(64);
    let unbounded = prepare_context(&mut subject_unbounded, &[])
        .unwrap()
        .unwrap();
    assert_eq!(image_count(&unbounded.payload), 7);
    assert_eq!(
        unbounded
            .context
            .payload_layout
            .as_ref()
            .unwrap()
            .vision_tokens,
        7 * 6
    );
}
