//! 出站媒体在发送前从主体家园或 CAS 读取并封存，只有图片才进行栅格化。
//!
//! The channel plugin says where an image lives; it has neither the Store nor
//! the subject's space. The runtime loads the bytes before the send is armed,
//! so an image that cannot be read refuses the message instead of leaving a
//! half-done effect, and seals them so the operation names the exact picture.
//!
//! Supported subject-addressed sources:
//! - `subject_file`: a regular file strictly under `<data_dir>/home`
//! - `stored_object`: a `blake3:<64hex>` object verified strictly in this subject's CAS
//! - `admitted_attachment`: an image attachment of an admitted channel message
//!
//! SVG inputs (in `/home/*.svg` or CAS) are automatically rasterized into a
//! bounded PNG via pure-Rust `resvg` + `tiny-skia` before upload.

use std::path::{Component, Path, PathBuf};

use shenko_exec_host::svg_render::{SvgRenderOptions, looks_like_svg, render_svg_to_png};
use shenko_types::channel::{
    ADMITTED_ATTACHMENT_LOCATOR, ChannelDispatch, STORED_OBJECT_LOCATOR, SUBJECT_FILE_LOCATOR,
};
use shenko_types::ids::EntityId;
use shenko_types::object::Digest;

/// Largest image taken from the subject's space or CAS.
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// A private copy the plugin uploads from. It is removed when dropped.
pub(crate) struct LocalCopy(PathBuf);

impl LocalCopy {
    /// Point the armed dispatch at this copy. The durable operation keeps the
    /// place the subject named.
    pub(crate) fn attach(&self, dispatch: &mut ChannelDispatch) {
        dispatch.attachments[0].locator.path = Some(self.0.display().to_string());
    }
}

impl Drop for LocalCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 解析待发送的本地媒体并封存。没有附件或由平台下载时返回 None。
pub(crate) fn load(
    store: &shenko_store::Store,
    home: &Path,
    intent_id: EntityId,
    dispatch: &mut ChannelDispatch,
) -> Result<Option<LocalCopy>, String> {
    let Some(attachment) = dispatch.attachments.first_mut() else {
        return Ok(None);
    };
    let binary = matches!(attachment.kind.as_str(), "video" | "voice" | "file");
    let limit = if binary {
        shenko_channel_adapters::qq_official::api::MEDIA_HARD_LIMIT
    } else {
        MAX_IMAGE_BYTES
    };
    let (raw_bytes, existing_object, source_hint) = match attachment.locator.kind.as_str() {
        SUBJECT_FILE_LOCATOR => {
            let guest = attachment.locator.path.as_deref().unwrap_or_default();
            let bytes = subject_file(home, guest, limit)?;
            let name = Path::new(guest)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_owned);
            (bytes, None, name)
        }
        STORED_OBJECT_LOCATOR => {
            let digest_str = attachment
                .locator
                .params
                .as_ref()
                .and_then(|params| params["digest"].as_str())
                .ok_or("媒体引用缺少对象编号，消息未发送")?;
            let digest = Digest(digest_str.to_owned());
            if digest.canonical_blake3_hex().is_none() {
                return Err("媒体对象编号格式无效，消息未发送".into());
            }
            let len = store
                .cas
                .object_len(&digest)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| format!("存储中不存在对象 {digest}，消息未发送"))?;
            if len == 0 || len > limit {
                return Err(format!("对象 {digest} 为空或超过 {limit} 字节，消息未发送"));
            }
            let bytes = store
                .cas
                .read_object(&digest)
                .map_err(|error| error.to_string())?;
            if Digest::blake3(&bytes) != digest {
                return Err("媒体对象与摘要不符".into());
            }
            (bytes, None, attachment.name.clone())
        }
        ADMITTED_ATTACHMENT_LOCATOR => {
            let params = attachment.locator.params.clone().unwrap_or_default();
            let event_id = params["event_id"]
                .as_str()
                .and_then(|id| id.parse().ok())
                .ok_or("图片引用缺少事件编号")?;
            let object = store
                .admitted_attachment(
                    event_id,
                    params["attachment_id"].as_str().unwrap_or_default(),
                )
                .map_err(|error| error.to_string())?
                .ok_or("运行时没有取回这张图片的内容，消息未发送")?;
            let bytes = store
                .web_attachment_bytes(&object.digest)
                .map_err(|error| error.to_string())?;
            (bytes, Some(object), attachment.name.clone())
        }
        _ => return Ok(None),
    };

    let (bytes, mime, rasterized_svg) = if binary {
        (raw_bytes, "application/octet-stream", false)
    } else if let Some(mime) = shenko_store::web_attachment::raster_media_type(&raw_bytes) {
        (raw_bytes, mime, false)
    } else if looks_like_svg(&raw_bytes)
        || source_hint
            .as_deref()
            .is_some_and(|name| name.to_ascii_lowercase().ends_with(".svg"))
    {
        let rendered = render_svg_to_png(&raw_bytes, &SvgRenderOptions::default())
            .map_err(|error| format!("SVG 转 PNG 失败：{error}，消息未发送"))?;
        if rendered.png_bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err("SVG 渲染后的 PNG 超过 20 MB，消息未发送".into());
        }
        (rendered.png_bytes, "image/png", true)
    } else {
        return Err("这个文件不是可识别的图片（支持 PNG/JPEG/GIF/WebP/SVG），消息未发送".into());
    };

    let object = match existing_object {
        Some(obj) if !rasterized_svg => obj,
        _ => store
            .cas
            .seal_object(&bytes, mime, "channel_attachments", "bytes", 1)
            .map_err(|error| error.to_string())?
            .object,
    };
    attachment.object = Some(object);
    attachment.mime = Some(mime.to_owned());
    attachment.bytes = Some(bytes.len() as u64);
    if binary {
        attachment.name = attachment.name.take().or(source_hint);
    } else {
        attachment.name = Some(upload_filename(
            attachment.name.as_deref().or(source_hint.as_deref()),
            mime,
            rasterized_svg,
        ));
    }
    use std::io::Write;
    let path = std::env::temp_dir().join(format!("shenko-media-{intent_id}-{}", EntityId::new()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).map_err(|error| format!("媒体临时副本创建失败：{error}"))?;
    let copy = LocalCopy(path);
    file.write_all(&bytes).map_err(|error| format!("媒体临时副本写入失败：{error}"))?;
    Ok(Some(copy))
}

fn upload_filename(source_hint: Option<&str>, mime: &str, rasterized_svg: bool) -> String {
    let ext = match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/avif" => "avif",
        _ => "bin",
    };
    match source_hint.filter(|s| !s.trim().is_empty()) {
        Some(name) if rasterized_svg => {
            let stem = Path::new(name)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("image");
            format!("{stem}.png")
        }
        Some(name) => name.to_owned(),
        None => format!("image.{ext}"),
    }
}

/// Read one regular file below `/home`. A link that leads out of it is refused.
fn subject_file(home: &Path, guest: &str, limit: u64) -> Result<Vec<u8>, String> {
    let relative = Path::new(
        guest
            .strip_prefix("/home/")
            .ok_or("图片路径不在 /home 下")?,
    );
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err("图片路径无效".into());
    }
    let missing = |error: std::io::Error| format!("读不到图片 {guest}：{error}，消息未发送");
    let root = home.canonicalize().map_err(missing)?;
    let path = root.join(relative).canonicalize().map_err(missing)?;
    if !path.starts_with(&root) {
        return Err("图片路径指向 /home 以外".into());
    }
    use std::io::Read;
    let meta = std::fs::metadata(&path).map_err(missing)?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > limit {
        return Err(format!("{guest} 不是非空普通文件或超过 {limit} 字节"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .map_err(missing)?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(missing)?;
    if bytes.is_empty() || bytes.len() as u64 > limit {
        return Err("媒体为空或超限".into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use shenko_types::channel::{
        AttachmentLocator, ChannelAction, ChannelAttachment, ChannelDispatch,
        STORED_OBJECT_LOCATOR, SUBJECT_FILE_LOCATOR,
    };
    use shenko_types::ids::EntityId;
    use shenko_types::object::Digest;

    fn dispatch_with(kind: &str, path: Option<&str>, params: Option<serde_json::Value>) -> ChannelDispatch {
        ChannelDispatch {
            channel: "qq-official".into(),
            action: ChannelAction::Send,
            platform_action: "send_group_message".into(),
            params: json!({}),
            account: "qq:1".into(),
            tenant: None,
            conversation: Some("room".into()),
            attachments: vec![ChannelAttachment {
                attachment_id: "image".into(),
                kind: "image".into(),
                name: None,
                mime: None,
                bytes: None,
                hash: None,
                locator: AttachmentLocator {
                    kind: kind.into(),
                    host: None,
                    path: path.map(str::to_owned),
                    url: None,
                    params,
                },
                object: None,
                expires_at: None,
                perceived: Vec::new(),
            }],
            contract_digest: Digest::blake3(b"test"),
            acceptance_predicate: "ok".into(),
            echo: None,
        }
    }

    #[test]
    fn only_files_inside_home_are_read() {
        let dir = std::env::temp_dir().join(format!("shenko-outbound-{}", EntityId::new()));
        let home = dir.join("home");
        std::fs::create_dir_all(home.join("pic")).unwrap();
        std::fs::write(home.join("pic/a.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(dir.join("key"), "secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("key"), home.join("link.png")).unwrap();
        assert_eq!(
            super::subject_file(&home, "/home/pic/a.png", super::MAX_IMAGE_BYTES).unwrap(),
            b"\x89PNG\r\n\x1a\n"
        );
        for refused in ["/home/../key", "/home/pic", "/home/none.png", "/etc/passwd"] {
            assert!(
                super::subject_file(&home, refused, super::MAX_IMAGE_BYTES).is_err(),
                "{refused}"
            );
        }
        #[cfg(unix)]
        assert!(super::subject_file(&home, "/home/link.png", super::MAX_IMAGE_BYTES).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn load_resolves_stored_objects_and_auto_rasterizes_svg() {
        let dir = std::env::temp_dir().join(format!("shenko-outbound-svg-{}", EntityId::new()));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let store = shenko_store::Store::open(dir.join("store.db"), dir.join("cas")).unwrap();

        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="48"><rect width="64" height="48" fill="#336699"/></svg>"##;
        std::fs::write(home.join("cat96.svg"), svg).unwrap();

        // 1. /home/cat96.svg auto-rasterizes to PNG
        let mut d_svg = dispatch_with(SUBJECT_FILE_LOCATOR, Some("/home/cat96.svg"), None);
        let copy = super::load(&store, &home, EntityId::new(), &mut d_svg)
            .unwrap()
            .expect("local copy");
        copy.attach(&mut d_svg);
        let png_bytes = std::fs::read(d_svg.attachments[0].locator.path.as_deref().unwrap()).unwrap();
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(d_svg.attachments[0].mime.as_deref(), Some("image/png"));
        assert_eq!(d_svg.attachments[0].name.as_deref(), Some("cat96.png"));

        // 2. CAS stored_object (PNG and SVG) resolves strictly through Store CAS
        let sealed_png = store
            .cas
            .seal_object(&png_bytes, "image/png", "test", "bytes", 1)
            .unwrap()
            .object;
        let mut d_cas = dispatch_with(
            STORED_OBJECT_LOCATOR,
            None,
            Some(json!({"digest": sealed_png.digest.0})),
        );
        let copy2 = super::load(&store, &home, EntityId::new(), &mut d_cas)
            .unwrap()
            .expect("cas copy");
        copy2.attach(&mut d_cas);
        assert_eq!(d_cas.attachments[0].mime.as_deref(), Some("image/png"));

        let sealed_svg = store
            .cas
            .seal_object(svg, "image/svg+xml", "test", "bytes", 1)
            .unwrap()
            .object;
        let mut d_cas_svg = dispatch_with(
            STORED_OBJECT_LOCATOR,
            None,
            Some(json!({"digest": sealed_svg.digest.0})),
        );
        let copy3 = super::load(&store, &home, EntityId::new(), &mut d_cas_svg)
            .unwrap()
            .expect("cas svg copy");
        copy3.attach(&mut d_cas_svg);
        assert_eq!(d_cas_svg.attachments[0].mime.as_deref(), Some("image/png"));

        // 3. Missing CAS object & non-image refused
        let missing_digest = Digest::blake3(b"not stored");
        let mut d_missing = dispatch_with(
            STORED_OBJECT_LOCATOR,
            None,
            Some(json!({"digest": missing_digest.0})),
        );
        assert!(super::load(&store, &home, EntityId::new(), &mut d_missing).is_err());

        let text_obj = store
            .cas
            .seal_object(b"plain text", "text/plain", "test", "bytes", 1)
            .unwrap()
            .object;
        let mut d_text = dispatch_with(
            STORED_OBJECT_LOCATOR,
            None,
            Some(json!({"digest": text_obj.digest.0})),
        );
        assert!(super::load(&store, &home, EntityId::new(), &mut d_text).is_err());

        d_text.attachments[0].kind = "file".into();
        d_text.attachments[0].name = Some("note.txt".into());
        let binary = super::load(&store, &home, EntityId::new(), &mut d_text)
            .unwrap()
            .unwrap();
        binary.attach(&mut d_text);
        assert_eq!(
            std::fs::read(d_text.attachments[0].locator.path.as_ref().unwrap()).unwrap(),
            b"plain text"
        );
        assert_eq!(
            d_text.attachments[0].object.as_ref().unwrap().digest,
            text_obj.digest
        );
        drop((copy, copy2, copy3, binary));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
