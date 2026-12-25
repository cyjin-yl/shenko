//! Request-local projection of original, admitted browser attachment objects.
//! No URLs, conversions, new CAS objects, or inference outside subject S0.
use std::{collections::HashMap, sync::Arc};

use shenko_broker::request::{InferencePart, PictureBytes};
use shenko_context_policy::{ItemRef, ModelCaps};
use shenko_store::{Store, web_attachment::WebAttachment};
use shenko_types::{error::ShenkoError, ids::EntityId, object::{Digest, ObjectRef}};

struct ValidatedImage {
    bytes: Arc<[u8]>,
    width: u32,
    height: u32,
}

pub(super) struct AttachmentProjection<'a> {
    store: &'a Store,
    scope: EntityId,
    caps: Option<&'a ModelCaps>,
    // A repeated source object shares its original bytes. Every actual image
    // occurrence is charged; metadata references alone never charge an image.
    images: HashMap<Digest, Option<ValidatedImage>>,
    lengths: HashMap<Digest, u64>,
    supplied: std::collections::HashSet<Digest>,
}

impl<'a> AttachmentProjection<'a> {
    pub(super) fn new(store: &'a Store, scope: EntityId, caps: Option<&'a ModelCaps>) -> Self {
        Self { store, scope, caps, images: HashMap::new(), lengths: HashMap::new(), supplied: Default::default() }
    }

    pub(super) fn original_input(&self, at: ItemRef) -> Result<Option<shenko_types::inbox::InboxEvent>, ShenkoError> {
        let record = self.store.branch_history_event(self.scope, at.event_id)?
            .ok_or_else(|| ShenkoError::conflict("attachment projection raw source missing"))?;
        if u64::try_from(record.seq).ok() != Some(at.seq) {
            return Err(ShenkoError::conflict("attachment projection raw source sequence differs"));
        }
        // StoreHistory deliberately preserves non-JSON user rows as text.
        // They have no typed inbox original to interpret as an attachment.
        let Ok(data) = serde_json::from_str::<serde_json::Value>(&record.data) else {
            return Ok(None);
        };
        data.get("inbox_event").map(serde::Deserialize::deserialize).transpose().map_err(Into::into)
    }

    pub(super) fn project(&mut self, event: &shenko_types::inbox::InboxEvent) -> Result<(Vec<InferencePart>, Vec<u32>), ShenkoError> {
        if event.source != shenko_store::web_input::WEB_INPUT_SOURCE {
            return self.project_channel_attachments(event);
        }
        let references = match event.payload.get("attachment_refs") {
            None => return Ok((Vec::new(), Vec::new())),
            Some(serde_json::Value::Array(references)) => references,
            Some(_) => return Err(ShenkoError::conflict("typed web attachment references must be an array")),
        };
        if references.len() > shenko_store::web_attachment::MAX_WEB_ATTACHMENTS {
            return Err(ShenkoError::conflict("typed web attachment count exceeds admission bound"));
        }
        let mut parts = Vec::new();
        let mut image_charges = Vec::new();
        let mut tokens = 0_u32;
        for reference in references {
            let attachment: WebAttachment = serde_json::from_value(reference.clone())?;
            attachment.validate().map_err(ShenkoError::conflict)?;
            // Cache only an identity whose original CAS object exists at the
            // declared length. This stat-sized check precedes all fallbacks;
            // whole bytes and their digest are checked only for actual images.
            match self.lengths.entry(attachment.digest.clone()) {
                std::collections::hash_map::Entry::Occupied(previous) => {
                    if *previous.get() != attachment.bytes {
                        return Err(ShenkoError::conflict("repeated attachment has conflicting admitted length"));
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    if !self.store.web_attachment_present(&attachment)? {
                        return Err(ShenkoError::conflict("attachment original missing or differs from admitted length"));
                    }
                    entry.insert(attachment.bytes);
                }
            }
            if !attachment.is_image() { continue; }
            let Some(vision) = self.caps.and_then(|caps| caps.vision)
                .filter(|vision| vision.patch_px > 0 && vision.max_image_context > 0) else {
                parts.push(InferencePart::Text { text: format!(
                    "[本轮附件 {}] 未观察到可用的视觉能力/图像预算；只提供原始附件文字信息，看不到画面。", attachment.digest.0) });
                continue;
            };
            // Vision metadata does not declare arbitrary MIME support. PNG is
            // the existing typed frame format; other declared rasters remain
            // explicitly unvalidated until a decoder/capability contract exists.
            if attachment.media_type != "image/png" {
                parts.push(InferencePart::Text { text: format!(
                    "[本轮附件 {}] {} 未经当前 PNG 验证路径验证，未传递画面，看不到画面。", attachment.digest.0, attachment.media_type) });
                continue;
            }
            if !self.images.contains_key(&attachment.digest) {
                let bytes = self.store.web_attachment_bytes(&attachment.digest)?;
                if bytes.len() as u64 != attachment.bytes || Digest::blake3(&bytes) != attachment.digest {
                    return Err(ShenkoError::conflict("attachment bytes differ from admitted digest/length"));
                }
                let image = validated_png(&bytes).map(|(width, height)| ValidatedImage {
                    bytes: Arc::from(bytes), width, height,
                });
                self.images.insert(attachment.digest.clone(), image);
            }
            let Some(ValidatedImage { bytes, width, height }) = self.images[&attachment.digest].as_ref() else {
                parts.push(InferencePart::Text { text: format!(
                    "[本轮附件 {}] 声明为 PNG，但未通过有界静态栅格解码验证；未传递画面，看不到画面。", attachment.digest.0) });
                continue;
            };
            if !self.supplied.insert(attachment.digest.clone()) {
                parts.push(InferencePart::Text { text: format!(
                    "[本轮附件 {}] 同一原始图像已在本请求中提供；此引用不重复发送或计费。", attachment.digest.0) });
                continue;
            }
            let charge = width.div_ceil(vision.patch_px)
                .checked_mul(height.div_ceil(vision.patch_px))
                .ok_or_else(|| ShenkoError::conflict("attachment image charge overflow"))?;
            tokens = tokens.checked_add(charge)
                .ok_or_else(|| ShenkoError::conflict("attachment total image charge overflow"))?;
            image_charges.push(charge);
            parts.push(InferencePart::Text { text: format!(
                "[本轮附件 {}] 原始 PNG 字节 {}×{}，图像输入如下。历史文字中的推理限制只描述当时的投影。",
                attachment.digest.0, width, height) });
            parts.push(InferencePart::image(attachment.media_type, Arc::clone(bytes)));
        }
        let _ = tokens;
        Ok((parts, image_charges))
    }

    /// Project CAS-sealed channel image attachments (`ChannelEnvelope::attachments`)
    /// through the same bounded CAS-integrity, static-raster and vision-budget
    /// boundary as browser attachments. Unresolved locators (`object: None`) are
    /// never fetched from S0.
    fn project_channel_attachments(
        &mut self,
        event: &shenko_types::inbox::InboxEvent,
    ) -> Result<(Vec<InferencePart>, Vec<u32>), ShenkoError> {
        let Ok(envelope) = serde_json::from_value::<shenko_types::channel::ChannelEnvelope>(
            event.payload.clone(),
        ) else {
            return Ok((Vec::new(), Vec::new()));
        };
        if envelope.attachments.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let mut parts = Vec::new();
        let mut image_charges = Vec::new();
        // Every attachment the subject cannot see is named with the reason:
        // the staged text only says "（附 x）", which reads as if the picture
        // had been delivered and could be looked at later.
        let label = |attachment: &shenko_types::channel::ChannelAttachment| match &attachment.name {
            Some(name) if !name.trim().is_empty() => format!("{} {}", attachment.kind, name),
            _ => attachment.kind.clone(),
        };
        let limit = shenko_store::web_attachment::MAX_WEB_ATTACHMENTS;
        if envelope.attachments.len() > limit {
            parts.push(InferencePart::Text {
                text: format!(
                    "[本轮频道附件] 这条消息共 {} 个附件，只投影前 {limit} 个；其余 {} 个未传递给你。",
                    envelope.attachments.len(),
                    envelope.attachments.len() - limit
                ),
            });
        }
        for attachment in envelope.attachments.iter().take(limit) {
            let Some(object) = attachment.object.as_ref() else {
                parts.push(InferencePart::Text {
                    text: format!(
                        "[本轮频道附件 {}] {}：运行时没有取回它的字节，内容未传递给你，你看不到它；目前也没有能事后打开它的工具，不要承诺稍后去看。",
                        attachment.attachment_id,
                        label(attachment)
                    ),
                });
                continue;
            };
            let declared_mime = attachment
                .mime
                .as_deref()
                .filter(|m| !m.trim().is_empty())
                .unwrap_or(object.media_type.as_str())
                .to_ascii_lowercase();
            if !attachment.perceived.is_empty() {
                parts.push(InferencePart::Text { text: format!("[本轮频道附件 {}] {}（{declared_mime}，编号 {}）",
                    attachment.attachment_id, label(attachment), object.digest.0) });
                for perceived in &attachment.perceived {
                    parts.push(InferencePart::Text { text: format!("[{}] {}", perceived.by, perceived.text) });
                    let (shown, charges) = self.project_pictures(&perceived.images, &perceived.moments)?;
                    parts.extend(shown);
                    image_charges.extend(charges);
                }
                continue;
            }
            // An animated picture is a short film, and only a still one is shown directly.
            let is_image = declared_mime != "image/gif"
                && (attachment.kind.eq_ignore_ascii_case("image") || declared_mime.starts_with("image/"));
            if !is_image {
                parts.push(InferencePart::Text {
                    text: format!(
                        "[本轮频道附件 {}] {}（{declared_mime}，编号 {}）：内容没有随消息给你，原件已保存；能打开它的工具可以用这个编号看它或听它。",
                        attachment.attachment_id,
                        label(attachment),
                        object.digest.0
                    ),
                });
                continue;
            }
            self.project_image("频道附件", object, &declared_mime, &mut parts, &mut image_charges)?;
        }
        Ok((parts, image_charges))
    }

    /// The pictures a tool answered with. Pictures with a time are a film: a
    /// model that watches video gets it as one, any other gets single pictures
    /// from all of it, as many as one request may hold.
    pub(super) fn project_tool_images(
        &mut self,
        result: Option<&serde_json::Value>,
    ) -> Result<(Vec<InferencePart>, Vec<u32>), ShenkoError> {
        let moments = result.and_then(|result| result.pointer("/observation/moments"))
            .and_then(|moments| <Vec<f64> as serde::Deserialize>::deserialize(moments).ok()).unwrap_or_default();
        self.project_pictures(&tool_images(result), &moments)
    }

    fn project_pictures(&mut self, images: &[ObjectRef], moments: &[f64]) -> Result<(Vec<InferencePart>, Vec<u32>), ShenkoError> {
        let moments = Some(moments).filter(|moments| moments.len() == images.len() && moments.len() > 1);
        let vision = self.caps.and_then(|caps| caps.vision).filter(|vision| vision.patch_px > 0 && vision.max_image_context > 0);
        let (mut parts, mut charges) = (Vec::new(), Vec::new());
        if let (Some(moments), Some((vision, clip))) = (moments, vision.and_then(|vision| Some((vision, vision.video_clip_frames?)))) {
            let clip = clip.max(1) as usize;
            for (objects, moments) in images.chunks(clip).zip(moments.chunks(clip)) {
                let mut frames: Vec<PictureBytes> = Vec::with_capacity(objects.len());
                let mut charge = 0_u32;
                for (index, object) in objects.iter().enumerate() {
                    let Some(image) = self.validated(object)? else { continue };
                    // Two frames share one step of the model's time.
                    if index % 2 == 0 {
                        charge = charge.saturating_add(image.width.div_ceil(vision.patch_px).saturating_mul(image.height.div_ceil(vision.patch_px)));
                    }
                    frames.push(Arc::clone(&image.bytes).into());
                }
                if frames.len() != objects.len() {
                    parts.push(InferencePart::Text { text: "[视频] 有的画面未通过验证，这一段没有传递给你，看不到画面。".into() });
                    continue;
                }
                let times = moments.iter().map(|at| format!("{at:.1}")).collect::<Vec<_>>().join("、");
                parts.push(InferencePart::Text { text: format!("[视频] 下面是一段视频，共 {} 帧，各帧在原片中的时间（秒）：{times}", frames.len()) });
                parts.push(InferencePart::Video { media_type: still_type(&frames[0]).into(), frames });
                charges.push(charge);
            }
            return Ok((parts, charges));
        }
        let limit = vision.and_then(|vision| vision.max_images_per_request).map_or(images.len(), |limit| limit as usize);
        let shown = if moments.is_some() { images.len().min(limit.max(1)) } else { images.len() };
        if shown < images.len() {
            parts.push(InferencePart::Text { text: format!("[图片] 共 {} 张，一次请求放不下，均匀取其中 {shown} 张。", images.len()) });
        }
        for index in (0..shown).map(|step| (2 * step + 1) * images.len() / (2 * shown)) {
            let object = &images[index];
            let at = moments.map(|moments| format!("（{:.1} 秒）", moments[index])).unwrap_or_default();
            self.project_image(&format!("工具图片 {}{at}", index + 1), object, &object.media_type, &mut parts, &mut charges)?;
        }
        Ok((parts, charges))
    }

    /// The original bytes of a sealed picture with its size, or nothing when it
    /// is not a sound still picture.
    fn validated(&mut self, object: &ObjectRef) -> Result<Option<&ValidatedImage>, ShenkoError> {
        if object.bytes == 0 || object.bytes > shenko_store::web_attachment::MAX_WEB_ATTACHMENT_BYTES { return Ok(None); }
        if !self.images.contains_key(&object.digest) {
            let bytes = self.store.web_attachment_bytes(&object.digest)?;
            if bytes.len() as u64 != object.bytes || Digest::blake3(&bytes) != object.digest {
                return Err(ShenkoError::conflict("channel attachment bytes differ from sealed digest/length"));
            }
            let image = revalidated_image_dimensions(&bytes).map(|(width, height)| ValidatedImage { bytes: Arc::from(bytes), width, height });
            self.images.insert(object.digest.clone(), image);
        }
        Ok(self.images[&object.digest].as_ref())
    }

    /// One sealed picture as a request part, or the reason it is not one.
    fn project_image(
        &mut self,
        label: &str,
        object: &ObjectRef,
        declared_mime: &str,
        parts: &mut Vec<InferencePart>,
        image_charges: &mut Vec<u32>,
    ) -> Result<(), ShenkoError> {
        let Some(vision) = self
            .caps
            .and_then(|caps| caps.vision)
            .filter(|vision| vision.patch_px > 0 && vision.max_image_context > 0)
        else {
            parts.push(InferencePart::Text {
                text: format!(
                    "[本轮{label} {}] 未观察到可用的视觉能力/图像预算；只提供原始附件文字信息，看不到画面。",
                    object.digest.0
                ),
            });
            return Ok(());
        };
        if object.bytes == 0 || object.bytes > shenko_store::web_attachment::MAX_WEB_ATTACHMENT_BYTES {
            parts.push(InferencePart::Text {
                text: format!(
                    "[本轮{label} {}] 图像字节大小超出允许范围（{} 字节）；未传递画面。",
                    object.digest.0, object.bytes
                ),
            });
            return Ok(());
        }
        let sound = self.validated(object)?.map(|image| (Arc::clone(&image.bytes), image.width, image.height));
        let Some((bytes, width, height)) = sound else {
            parts.push(InferencePart::Text {
                text: format!(
                    "[本轮{label} {}] {} 未通过有界 PNG/JPEG 静态栅格验证；未传递画面，看不到画面。",
                    object.digest.0, declared_mime
                ),
            });
            return Ok(());
        };
        if !self.supplied.insert(object.digest.clone()) {
            parts.push(InferencePart::Text {
                text: format!(
                    "[本轮{label} {}] 同一原始图像已在本请求中提供；此引用不重复发送或计费。",
                    object.digest.0
                ),
            });
            return Ok(());
        }
        let wire_mime = still_type(&bytes).to_string();
        let charge = width
            .div_ceil(vision.patch_px)
            .checked_mul(height.div_ceil(vision.patch_px))
            .ok_or_else(|| ShenkoError::conflict("channel attachment image charge overflow"))?;
        image_charges.push(charge);
        parts.push(InferencePart::Text {
            text: format!(
                "[本轮{label} {}] 原始 {} 图像 {}×{}，图像输入如下。",
                object.digest.0, wire_mime, width, height
            ),
        });
        parts.push(InferencePart::image(wire_mime, bytes));
        Ok(())
    }
}

/// The pictures of a recorded tool answer, in its order.
pub(crate) fn tool_images(result: Option<&serde_json::Value>) -> Vec<ObjectRef> {
    result
        .and_then(|result| {
            result
                .pointer("/observation/images")
                .or_else(|| result.pointer("/images"))
        })
        .and_then(|images| serde::Deserialize::deserialize(images).ok())
        .unwrap_or_default()
}

/// The media type of a picture that passed validation.
fn still_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") { "image/png" } else { "image/jpeg" }
}

/// Bounded static re-validation of an image already frozen in a payload.
/// The magic bytes pick the validator, exactly like admission; the result
/// is the (width, height) pair a rebinding may re-charge against.
pub fn revalidated_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        validated_png(bytes)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        validated_jpeg(bytes)
    } else {
        None
    }
}

/// Bounded static JPEG structural validator: verifies SOI (`FF D8`), a valid
/// SOF frame header with non-zero dimensions fitting within the decoded raster
/// byte cap, and EOI (`FF D9`) without allocating decoded pixels.
fn validated_jpeg(bytes: &[u8]) -> Option<(u32, u32)> {
    let limit = shenko_store::web_attachment::MAX_WEB_ATTACHMENT_BYTES;
    if bytes.len() < 4 || bytes.len() as u64 > limit || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2_usize;
    let mut dims: Option<(u32, u32)> = None;
    let mut saw_eoi = false;
    while i + 1 < bytes.len() {
        if bytes[i] != 0xFF {
            return None;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD9 {
            saw_eoi = true;
            break;
        }
        if marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        if marker == 0xDA {
            // Start of Scan: verify EOI marker appears at the tail of entropy data.
            if bytes.windows(2).rev().take(64).any(|w| w == [0xFF, 0xD9]) {
                saw_eoi = true;
            }
            break;
        }
        if i + 2 > bytes.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            return None;
        }
        // SOF0/1/2/3/5/6/7/9/10/11/13/14/15 carry frame height/width.
        if matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        ) && seg_len >= 7
        {
            let height = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            if width == 0 || height == 0 {
                return None;
            }
            let decoded_bytes = u64::from(width).checked_mul(u64::from(height))?.checked_mul(4)?;
            if decoded_bytes > limit.saturating_mul(4) {
                return None;
            }
            dims = Some((width, height));
        }
        i += seg_len;
    }
    saw_eoi.then_some(dims).flatten()
}

fn validated_png(bytes: &[u8]) -> Option<(u32, u32)> {
    // Limit both decoder-owned memory and the decoded raster. Admission's
    // compressed-byte bound alone cannot bound decompression allocations.
    let limit = shenko_store::web_attachment::MAX_WEB_ATTACHMENT_BYTES as usize;
    // png 0.17's row-drain inflater does not hard-reject excess IDAT output.
    // Independently enforce the exact scanline count BEFORE giving it input.
    bounded_png_image_data(bytes, limit as u64)?;
    let mut options = png::DecodeOptions::default();
    options.set_ignore_checksums(false);
    options.set_skip_ancillary_crc_failures(false);
    let mut decoder = png::Decoder::new_with_options(std::io::Cursor::new(bytes), options);
    decoder.set_limits(png::Limits { bytes: limit });
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    if info.width == 0 || info.height == 0 || info.animation_control.is_some() { return None; }
    let dimensions = (info.width, info.height);
    let size = reader.output_buffer_size();
    if size > limit { return None; }
    // Consume and validate all rows without retaining an unused decoded copy.
    while reader.next_row().ok()?.is_some() {}
    // Row completion alone does not validate IEND or post-IDAT chunk CRCs.
    reader.finish().ok()?;
    Some(dimensions)
}

fn bounded_png_image_data(bytes: &[u8], limit: u64) -> Option<()> {
    if bytes.get(..8)? != b"\x89PNG\r\n\x1a\n" { return None; }
    let mut offset = 8_usize;
    let mut expected = None;
    let mut inflater = flate2::Decompress::new(true);
    let mut ended = false;
    let mut metadata_output = 0_u64;
    while offset < bytes.len() {
        let header = bytes.get(offset..offset.checked_add(8)?)?;
        let length = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
        let kind = &header[4..8];
        let start = offset.checked_add(8)?;
        let end = start.checked_add(length)?;
        let data = bytes.get(start..end)?;
        offset = end.checked_add(4)?;
        bytes.get(end..offset)?; // Every chunk must include its CRC.
        if expected.is_none() {
            if kind != b"IHDR" { return None; }
            expected = Some(png_scanline_bytes(data, limit)?);
        } else if kind == b"IHDR" || kind == b"acTL" || kind == b"fcTL" || kind == b"fdAT" {
            return None;
        }
        if kind == b"IDAT" {
            let expected = expected?;
            if ended {
                if !data.is_empty() { return None; }
            } else {
                ended = inflate_chunk(&mut inflater, data, expected)?;
                if ended && inflater.total_out() != expected { return None; }
            }
        }
        // Text/profile streams also reach the full PNG decoder. Admit their
        // actual output under the same aggregate bound before that decoder
        // can inflate them, including chunks appearing after IDAT.
        let compressed = match kind {
            b"iCCP" | b"zTXt" => {
                let separator = data.iter().position(|byte| *byte == 0)?;
                if separator == 0 || separator > 79 || *data.get(separator + 1)? != 0 { return None; }
                Some(data.get(separator + 2..)?)
            }
            b"iTXt" => {
                let separator = data.iter().position(|byte| *byte == 0)?;
                if separator == 0 || separator > 79 { return None; }
                let flag = *data.get(separator + 1)?;
                if flag > 1 || *data.get(separator + 2)? != 0 { return None; }
                let language = data.get(separator + 3..)?;
                let translated = language.get(language.iter().position(|byte| *byte == 0)? + 1..)?;
                let text = translated.get(translated.iter().position(|byte| *byte == 0)? + 1..)?;
                (flag == 1).then_some(text)
            }
            _ => None,
        };
        if let Some(compressed) = compressed {
            let remaining = limit.checked_sub(expected?)?.checked_sub(metadata_output)?;
            let mut metadata = flate2::Decompress::new(true);
            if !inflate_chunk(&mut metadata, compressed, remaining)? { return None; }
            metadata_output = metadata_output.checked_add(metadata.total_out())?;
        }
        if kind == b"IEND" {
            return (data.is_empty() && offset == bytes.len() && ended).then_some(());
        }
    }
    None
}

/// A caller-owned output buffer is the hard boundary, including one sentinel
/// byte for overflow detection. False means another IDAT chunk is required.
fn inflate_chunk(inflater: &mut flate2::Decompress, mut input: &[u8], maximum: u64) -> Option<bool> {
    let mut output = [0_u8; 8192];
    loop {
        let before_in = inflater.total_in();
        let before_out = inflater.total_out();
        let available = maximum.checked_sub(before_out)?.checked_add(1)?;
        let capacity = output.len().min(usize::try_from(available).ok()?);
        let status = inflater.decompress(input, &mut output[..capacity], flate2::FlushDecompress::None).ok()?;
        let consumed = usize::try_from(inflater.total_in().checked_sub(before_in)?).ok()?;
        input = input.get(consumed..)?;
        if inflater.total_out() > maximum { return None; }
        if status == flate2::Status::StreamEnd { return input.is_empty().then_some(true); }
        if consumed == 0 && inflater.total_out() == before_out {
            return input.is_empty().then_some(false);
        }
    }
}

fn png_scanline_bytes(header: &[u8], limit: u64) -> Option<u64> {
    if header.len() != 13 || header[10] != 0 || header[11] != 0 { return None; }
    let width = u64::from(u32::from_be_bytes(header[..4].try_into().ok()?));
    let height = u64::from(u32::from_be_bytes(header[4..8].try_into().ok()?));
    if width == 0 || height == 0 { return None; }
    let depth = header[8];
    let channels = match (header[9], depth) {
        (0, 1 | 2 | 4 | 8 | 16) => 1_u64,
        (2, 8 | 16) => 3,
        (3, 1 | 2 | 4 | 8) => 1,
        (4, 8 | 16) => 2,
        (6, 8 | 16) => 4,
        _ => return None,
    };
    let bits = channels.checked_mul(u64::from(depth))?;
    let passes: &[(u64, u64, u64, u64)] = match header[12] {
        0 => &[(0, 0, 1, 1)],
        1 => &[(0, 0, 8, 8), (4, 0, 8, 8), (0, 4, 4, 8),
            (2, 0, 4, 4), (0, 2, 2, 4), (1, 0, 2, 2), (0, 1, 1, 2)],
        _ => return None,
    };
    let mut total = 0_u64;
    for &(x, y, dx, dy) in passes {
        if width <= x || height <= y { continue; }
        let columns = (width - x).div_ceil(dx);
        let rows = (height - y).div_ceil(dy);
        let scanline = columns.checked_mul(bits)?.div_ceil(8).checked_add(1)?;
        total = total.checked_add(scanline.checked_mul(rows)?)?;
        if total > limit { return None; }
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::{bounded_png_image_data, validated_png};
    use std::io::Write as _;

    #[test]
    fn subject_attachment_adam7_idat_split_and_aggregate_metadata_boundaries() {
        fn compressed(bytes: &[u8]) -> Vec<u8> {
            let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(bytes).unwrap();
            encoder.finish().unwrap()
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
        // Packed grayscale, including empty Adam7 passes. These literal
        // filtered rows are independent of the production scanline formula:
        // 1x1 has one two-byte row; 3x2 has four two-byte pass rows.
        for (width, height, filtered) in [(1_u32, 1_u32, &[0_u8; 2][..]), (3, 2, &[0_u8; 8][..])] {
            for after_idat in [false, true] {
                for metadata_count in [1, 2] {
                    let mut header = Vec::new();
                    header.extend_from_slice(&width.to_be_bytes());
                    header.extend_from_slice(&height.to_be_bytes());
                    header.extend_from_slice(&[1, 0, 0, 0, 1]);
                    let mut text = b"key\0\0".to_vec();
                    text.extend_from_slice(&compressed(b"abcde"));
                    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
                    chunk(&mut png, b"IHDR", &header);
                    if !after_idat {
                        for _ in 0..metadata_count { chunk(&mut png, b"zTXt", &text); }
                    }
                    // Empty IDAT plus single-byte boundaries exercise zlib
                    // header, body and checksum continuation independently.
                    chunk(&mut png, b"IDAT", &[]);
                    for byte in compressed(filtered).chunks(1) { chunk(&mut png, b"IDAT", byte); }
                    chunk(&mut png, b"IDAT", &[]);
                    if after_idat {
                        for _ in 0..metadata_count { chunk(&mut png, b"zTXt", &text); }
                    }
                    chunk(&mut png, b"IEND", &[]);
                    let exact = filtered.len() as u64 + metadata_count * 5;
                    assert_eq!(bounded_png_image_data(&png, exact), Some(()));
                    assert_eq!(bounded_png_image_data(&png, exact - 1), None);
                    assert_eq!(bounded_png_image_data(&png, exact + 1), Some(()));
                    assert_eq!(validated_png(&png), Some((width, height)));
                }
            }
        }
    }

    #[test]
    fn validated_jpeg_accepts_bounded_sof_and_rejects_malformed_bytes() {
        let mut jpeg = Vec::new();
        jpeg.extend_from_slice(&[0xFF, 0xD8]); // SOI
        jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x10, 0x00, 0x20, 0x01, 0x01, 0x11, 0x00]); // SOF0 32x16
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]); // SOS
        jpeg.extend_from_slice(&[0x00, 0xFF, 0xD9]); // EOI
        assert_eq!(super::validated_jpeg(&jpeg), Some((32, 16)));
        assert_eq!(super::validated_jpeg(b"declared jpeg"), None);
        assert_eq!(super::validated_jpeg(&jpeg[..jpeg.len() - 2]), None);
    }
}

#[cfg(test)]
mod film_tests {
    use super::*;

    #[test]
    fn a_film_from_a_tool_is_video_where_the_model_watches_and_single_pictures_elsewhere() {
        let dir = std::env::temp_dir().join(format!("shenko-film-{}", EntityId::new()));
        std::fs::create_dir(&dir).unwrap();
        let store = Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap();
        let images = (0..20_u8).map(|shade| {
            let mut bytes = Vec::new();
            let mut encoder = png::Encoder::new(&mut bytes, 28, 28);
            encoder.set_color(png::ColorType::Grayscale);
            encoder.write_header().unwrap().write_image_data(&[shade; 28 * 28]).unwrap();
            store.cas.seal_object(&bytes, "image/png", "plugin-picture", "bytes", 1).unwrap().object
        }).collect::<Vec<_>>();
        let moments = (0..20).map(f64::from).collect::<Vec<_>>();
        let result = serde_json::json!({"observation": {"images": images, "moments": moments}});
        let project = |video_clip_frames| {
            let caps = ModelCaps { model_id: "m".into(), max_context: 32768, vision: Some(shenko_context_policy::VisionCaps {
                max_image_context: 32768, patch_px: 14, max_images_per_request: Some(5), video_clip_frames }) };
            AttachmentProjection::new(&store, EntityId::new(), Some(&caps)).project_tool_images(Some(&result)).unwrap()
        };
        let texts = |parts: &[InferencePart]| parts.iter().filter_map(|part| match part {
            InferencePart::Text { text } => Some(text.clone()), _ => None }).collect::<String>();

        // 16 + 4 frames; two frames share one charge of 2 x 2 patches.
        let (parts, charges) = project(Some(16));
        let clips = parts.iter().filter_map(|part| match part { InferencePart::Video { frames, .. } => Some(frames.len()), _ => None }).collect::<Vec<_>>();
        assert_eq!((clips, charges), (vec![16, 4], vec![32, 8]));
        assert!(texts(&parts).contains("16.0、17.0、18.0、19.0"));

        // Five pictures fit into a request, and they come from all of the film.
        let (parts, charges) = project(None);
        assert_eq!((parts.iter().filter(|part| part.is_visual()).count(), charges.len()), (5, 5));
        for at in ["2.0 秒", "10.0 秒", "18.0 秒"] { assert!(texts(&parts).contains(at), "{}", texts(&parts)); }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
