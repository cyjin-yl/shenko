//! The bytes of an image the subject sends with a message.
//!
//! The channel plugin says where an image lives; it has neither the Store nor
//! the subject's space. The runtime loads the bytes before the send is armed,
//! so an image that cannot be read refuses the message instead of leaving a
//! half-done effect, and seals them so the operation names the exact picture.

use std::path::{Component, Path, PathBuf};

use shenko_types::channel::{ADMITTED_ATTACHMENT_LOCATOR, ChannelDispatch, SUBJECT_FILE_LOCATOR};
use shenko_types::ids::EntityId;

/// Largest image taken from the subject's space.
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

/// Load the image a described message carries. `None` when there is none, or
/// when the platform fetches it itself.
pub(crate) fn load(
    store: &shenko_store::Store, home: &Path, intent_id: EntityId, dispatch: &mut ChannelDispatch,
) -> Result<Option<LocalCopy>, String> {
    let Some(attachment) = dispatch.attachments.first_mut() else { return Ok(None) };
    let bytes = match attachment.locator.kind.as_str() {
        SUBJECT_FILE_LOCATOR => {
            let bytes = subject_file(home, attachment.locator.path.as_deref().unwrap_or_default())?;
            let sealed = store.cas.seal_object(&bytes, media_type(&bytes)?, "channel_attachments", "bytes", 1)
                .map_err(|error| error.to_string())?;
            attachment.object = Some(sealed.object);
            bytes
        }
        ADMITTED_ATTACHMENT_LOCATOR => {
            let params = attachment.locator.params.clone().unwrap_or_default();
            let event_id = params["event_id"].as_str().and_then(|id| id.parse().ok()).ok_or("图片引用缺少事件编号")?;
            let object = store.admitted_attachment(event_id, params["attachment_id"].as_str().unwrap_or_default())
                .map_err(|error| error.to_string())?
                .ok_or("运行时没有取回这张图片的内容，消息未发送")?;
            let bytes = store.web_attachment_bytes(&object.digest).map_err(|error| error.to_string())?;
            attachment.object = Some(object);
            bytes
        }
        _ => return Ok(None),
    };
    attachment.mime = Some(media_type(&bytes)?.to_owned());
    attachment.bytes = Some(bytes.len() as u64);
    let copy = LocalCopy(std::env::temp_dir().join(format!("shenko-image-{intent_id}")));
    std::fs::write(&copy.0, &bytes).map_err(|error| format!("图片临时副本写入失败：{error}"))?;
    Ok(Some(copy))
}

fn media_type(bytes: &[u8]) -> Result<&'static str, String> {
    shenko_store::web_attachment::raster_media_type(bytes).ok_or_else(|| "这个文件不是可识别的图片，消息未发送".into())
}

/// Read one regular file below `/home`. A link that leads out of it is refused.
fn subject_file(home: &Path, guest: &str) -> Result<Vec<u8>, String> {
    let relative = Path::new(guest.strip_prefix("/home/").ok_or("图片路径不在 /home 下")?);
    if !relative.components().all(|part| matches!(part, Component::Normal(_))) {
        return Err("图片路径无效".into());
    }
    let missing = |error: std::io::Error| format!("读不到图片 {guest}：{error}，消息未发送");
    let root = home.canonicalize().map_err(missing)?;
    let path = root.join(relative).canonicalize().map_err(missing)?;
    if !path.starts_with(&root) {
        return Err("图片路径指向 /home 以外".into());
    }
    let meta = std::fs::metadata(&path).map_err(missing)?;
    if !meta.is_file() || meta.len() > MAX_IMAGE_BYTES {
        return Err(format!("{guest} 不是文件，或超过 20 MB，消息未发送"));
    }
    std::fs::read(&path).map_err(missing)
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_files_inside_home_are_read() {
        let dir = std::env::temp_dir().join(format!("shenko-outbound-{}", shenko_types::ids::EntityId::new()));
        let home = dir.join("home");
        std::fs::create_dir_all(home.join("pic")).unwrap();
        std::fs::write(home.join("pic/a.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(dir.join("key"), "secret").unwrap();
        std::os::unix::fs::symlink(dir.join("key"), home.join("link.png")).unwrap();
        assert_eq!(super::subject_file(&home, "/home/pic/a.png").unwrap(), b"\x89PNG\r\n\x1a\n");
        for refused in ["/home/../key", "/home/link.png", "/home/pic", "/home/none.png", "/etc/passwd"] {
            assert!(super::subject_file(&home, refused).is_err(), "{refused}");
        }
        assert!(super::media_type(b"secret").is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
