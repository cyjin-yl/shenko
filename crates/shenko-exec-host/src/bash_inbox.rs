//! Bounded read-only `/inbox/` attachment index mount for the WASI `bash` sandbox.
//!
//! Exposes recent admitted inbound attachments (from channels and Web UI) under
//! `/inbox/` with safe short readable filenames alongside `/inbox/index.json`
//! mapping each entry to its canonical `blake3:<64hex>` digest, `/objects/<64hex>`
//! path, MIME type, byte length, and source event. Strictly read-only and
//! bounded in file count, per-file size, and total bytes; reuses the exact same
//! CAS verification as `OpenObjects`.

use serde::Serialize;
use shenko_store::Store;
use shenko_types::ids::EntityId;
use shenko_wasm::{MountMode, MountSpec};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use crate::wasi_task::PrepareError;

/// Guest mount point for the bounded read-only attachment index.
pub(crate) const INBOX_GUEST_PATH: &str = "/inbox";
/// Maximum number of attachment files materialized under `/inbox/`.
pub(crate) const MAX_INBOX_FILES: usize = 32;
/// Maximum single attachment file size materialized under `/inbox/` (16 MiB).
pub(crate) const MAX_INBOX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum total bytes materialized across all files in `/inbox/` (32 MiB).
pub(crate) const MAX_INBOX_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum recent inbox events scanned to build `/inbox/`.
const MAX_SCAN_EVENTS: usize = 128;

#[derive(Debug, Serialize)]
struct InboxIndex {
    limits: InboxLimits,
    attachments: Vec<InboxEntry>,
}

#[derive(Debug, Serialize)]
struct InboxLimits {
    max_files: usize,
    max_file_bytes: u64,
    max_total_bytes: u64,
}

#[derive(Debug, Serialize)]
struct InboxEntry {
    file: Option<String>,
    path: Option<String>,
    digest: String,
    object_path: String,
    mime: String,
    bytes: u64,
    kind: String,
    source: String,
    event_id: String,
    materialized: bool,
}

/// Ephemeral host directory backing the read-only `/inbox/` mount for one
/// `bash` execution. Removed automatically when dropped.
pub(crate) struct OpenInbox(PathBuf);

impl OpenInbox {
    pub(crate) fn open(
        store: &Store,
        agent_id: EntityId,
        base: &Path,
        stale_age: Duration,
    ) -> std::result::Result<Self, PrepareError> {
        Self::open_with_limits(
            store,
            agent_id,
            base,
            stale_age,
            MAX_INBOX_FILES,
            MAX_INBOX_FILE_BYTES,
            MAX_INBOX_TOTAL_BYTES,
        )
    }

    fn open_with_limits(
        store: &Store,
        agent_id: EntityId,
        base: &Path,
        stale_age: Duration,
        max_files: usize,
        max_file_bytes: u64,
        max_total_bytes: u64,
    ) -> std::result::Result<Self, PrepareError> {
        let fault = |error: anyhow::Error| PrepareError::Fault(error);
        // Clean up leftovers from a previously crashed host process.
        for left in std::fs::read_dir(base).into_iter().flatten().flatten() {
            let age = left
                .metadata()
                .and_then(|about| about.modified())
                .ok()
                .and_then(|at| at.elapsed().ok());
            if age.is_some_and(|age| age > stale_age) {
                let _ = std::fs::remove_dir_all(left.path());
            }
        }
        let dir = base.join(EntityId::new().to_string());
        std::fs::create_dir_all(&dir).map_err(|err| fault(err.into()))?;
        let opened = Self(dir);

        let recent = store
            .recent_admitted_attachments(agent_id, MAX_SCAN_EVENTS, max_files.saturating_mul(2))
            .map_err(fault)?;

        let mut entries = Vec::new();
        let mut materialized_files = 0usize;
        let mut total_bytes = 0u64;

        for item in recent {
            let Some(hex) = item.digest.canonical_blake3_hex() else {
                continue;
            };
            let Some(actual_len) = store
                .cas
                .object_len(&item.digest)
                .map_err(|err| fault(err.into()))?
            else {
                continue;
            };
            let object_path = format!("/objects/{hex}");
            let can_materialize = materialized_files < max_files
                && actual_len <= max_file_bytes
                && total_bytes.saturating_add(actual_len) <= max_total_bytes;

            let (file, path, materialized) = if can_materialize {
                match store.cas.read_object(&item.digest) {
                    Ok(bytes) => {
                        let short = format!(
                            "{:02}_{}",
                            materialized_files + 1,
                            safe_short_name(item.name.as_deref(), &item.kind, &item.mime)
                        );
                        std::fs::write(opened.0.join(&short), &bytes)
                            .map_err(|err| fault(err.into()))?;
                        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                        materialized_files += 1;
                        let guest = format!("{INBOX_GUEST_PATH}/{short}");
                        (Some(short), Some(guest), true)
                    }
                    Err(_) => (None, None, false),
                }
            } else {
                (None, None, false)
            };

            entries.push(InboxEntry {
                file,
                path,
                digest: item.digest.0,
                object_path,
                mime: item.mime,
                bytes: actual_len,
                kind: item.kind,
                source: item.source,
                event_id: item.event_id.to_string(),
                materialized,
            });
        }

        let index = InboxIndex {
            limits: InboxLimits {
                max_files,
                max_file_bytes,
                max_total_bytes,
            },
            attachments: entries,
        };
        let index_bytes =
            serde_json::to_vec_pretty(&index).map_err(|err| fault(err.into()))?;
        std::fs::write(opened.0.join("index.json"), index_bytes)
            .map_err(|err| fault(err.into()))?;

        Ok(opened)
    }

    pub(crate) fn mount(&self) -> MountSpec {
        MountSpec::new(
            self.0.clone(),
            INBOX_GUEST_PATH,
            MountMode::ReadOnly,
            false,
            false,
        )
    }
}

impl Drop for OpenInbox {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(path = %self.0.display(), %error, "the inbox of a finished command stays behind");
        }
    }
}

fn extension_for_mime(mime: &str) -> &'static str {
    let base = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match base.as_str() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/avif" => "avif",
        "audio/amr" => "amr",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/mp4" | "audio/m4a" => "m4a",
        "audio/silk" => "silk",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "application/pdf" => "pdf",
        "application/json" => "json",
        "text/plain" => "txt",
        "text/markdown" => "md",
        _ => "bin",
    }
}

/// Sanitize an untrusted attachment name into a safe, short, single-component
/// ASCII filename (no path separators, no `..`, max 48 bytes, never `index.json`).
fn safe_short_name(raw_name: Option<&str>, kind: &str, mime: &str) -> String {
    let base = raw_name
        .and_then(|name| {
            // Strip any Unix or Windows path prefixes safely.
            name.rsplit(['/', '\\']).next()
        })
        .unwrap_or("")
        .trim();

    let mut clean = String::new();
    let mut prev_underscore = false;
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            clean.push(ch);
            prev_underscore = ch == '_';
        } else if !prev_underscore && !clean.is_empty() {
            clean.push('_');
            prev_underscore = true;
        }
    }
    let mut clean = clean.trim_matches(['.', '_', '-']).to_owned();
    // Collapse any double-dot sequences completely.
    while clean.contains("..") {
        clean = clean.replace("..", ".");
    }

    let ext = extension_for_mime(mime);
    let fallback_stem = match kind.to_ascii_lowercase().as_str() {
        "image" => "image",
        "voice" | "audio" => "audio",
        "video" => "video",
        _ => "attachment",
    };

    if clean.is_empty() || clean.eq_ignore_ascii_case("index.json") {
        clean = format!("{fallback_stem}.{ext}");
    } else if !clean.contains('.') {
        clean.push('.');
        clean.push_str(ext);
    }

    if clean.len() > 48 {
        if let Some((stem, suffix)) = clean.rsplit_once('.')
            && !suffix.is_empty()
            && suffix.len() <= 10
        {
            let keep = 48usize.saturating_sub(suffix.len() + 1);
            clean = format!("{}.{suffix}", &stem[..stem.len().min(keep)]);
        } else {
            clean.truncate(48);
        }
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixture::store_with_subject;
    use serde_json::json;

    #[test]
    fn open_inbox_exposes_bounded_read_only_attachments_and_sanitizes_names() {
        let (dir, store, agent_id, _, _) = store_with_subject("bash-inbox").unwrap();

        let png = b"\x89PNG\r\n\x1a\nsmall-png";
        let big = vec![b'X'; 200];
        let png_att = store
            .seal_web_attachment(png, "../../etc/passwd/../cat photo.png", "image/png")
            .unwrap();
        let big_att = store
            .seal_web_attachment(&big, "huge.bin", "application/octet-stream")
            .unwrap();

        let web_event_id = EntityId::new();
        store
            .admit_inbox_event(
                web_event_id,
                agent_id,
                "message",
                "web_ui",
                &json!({
                    "event_id": web_event_id,
                    "kind": "message",
                    "source": "web_ui",
                    "created_at": chrono::Utc::now(),
                    "payload": {
                        "text": "attached",
                        "attachment_refs": [png_att, big_att],
                    }
                }),
            )
            .unwrap();

        let inbox_base = dir.join("shell-inbox");
        let opened = OpenInbox::open_with_limits(
            &store,
            agent_id,
            &inbox_base,
            Duration::from_secs(60),
            4,
            100, // big (200 B) exceeds per-file limit, png fits
            500,
        )
        .unwrap();

        let mount = opened.mount();
        assert_eq!(mount.guest_path, INBOX_GUEST_PATH);
        assert_eq!(mount.mode, MountMode::ReadOnly);

        let index: serde_json::Value =
            serde_json::from_slice(&std::fs::read(opened.0.join("index.json")).unwrap()).unwrap();
        let list = index["attachments"].as_array().unwrap();
        assert_eq!(list.len(), 2);

        // First attachment materialized with sanitized filename
        assert_eq!(list[0]["materialized"], true);
        let short_name = list[0]["file"].as_str().unwrap();
        assert!(short_name.starts_with("01_"));
        assert!(!short_name.contains(".."));
        assert!(!short_name.contains('/'));
        assert_eq!(std::fs::read(opened.0.join(short_name)).unwrap(), png);
        assert_eq!(list[0]["digest"], png_att.digest.0);

        // Second attachment skipped from materialization due to size bound, but still indexed
        assert_eq!(list[1]["materialized"], false);
        assert!(list[1]["file"].is_null());
        assert_eq!(list[1]["digest"], big_att.digest.0);
        assert!(list[1]["object_path"].as_str().unwrap().starts_with("/objects/"));

        let temp_path = opened.0.clone();
        drop(opened);
        assert!(!temp_path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
