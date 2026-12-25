//! Sandbox `/home/` path containment, local file preview resolution, screenshot
//! mirroring, and managed browser download sealing.
//!
//! Security boundary: every guest path under `/home/...` (or `shenko-home:///...`
//! / `file:///home/...`) is validated strictly against the canonical `<data_dir>/home`
//! root. `..` traversal, NUL bytes, non-empty URL authorities, and symlinks
//! escaping `<data_dir>/home` are always rejected.

use anyhow::{Context, Result, anyhow, bail, ensure};
use std::path::{Component, Path, PathBuf};

/// Largest downloaded file sealed directly into CAS (64 MiB).
pub(super) const MAX_SEALED_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;
/// Relative directory inside `/home` for browser screenshots.
const SCREENSHOTS_SUBDIR: &str = ".browser/screenshots";
/// Relative directory inside `/home` for browser downloads.
const DOWNLOADS_SUBDIR: &str = ".browser/downloads";

/// Validate a guest `/home/...` relative path and reject traversal or control bytes.
fn parse_home_relative(guest: &str) -> Result<PathBuf> {
    ensure!(!guest.contains('\0'), "sandbox path contains a NUL byte");
    let rest = guest
        .strip_prefix("/home/")
        .ok_or_else(|| anyhow!("sandbox path must live under /home/: {guest}"))?;
    let relative = Path::new(rest);
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                let text = part
                    .to_str()
                    .ok_or_else(|| anyhow!("sandbox path contains invalid UTF-8"))?;
                ensure!(!text.is_empty(), "sandbox path contains an empty segment");
                parts.push(part);
            }
            _ => bail!("sandbox path must not contain traversal or root segments: {guest}"),
        }
    }
    ensure!(!parts.is_empty(), "sandbox path must name a file under /home/");
    let mut clean = PathBuf::new();
    for part in parts {
        clean.push(part);
    }
    Ok(clean)
}

/// Resolve an existing regular file strictly inside `home_dir` for reading.
/// Rejects `..` traversal, symlinks pointing outside `home_dir`, and directories.
pub(crate) fn resolve_home_read(home_dir: &Path, guest: &str) -> Result<(PathBuf, String)> {
    let relative = parse_home_relative(guest)?;
    let root = home_dir
        .canonicalize()
        .with_context(|| format!("sandbox /home directory is unavailable: {}", home_dir.display()))?;
    let candidate = root.join(&relative);
    let canonical = candidate
        .canonicalize()
        .with_context(|| format!("sandbox file {guest} does not exist or cannot be read"))?;
    ensure!(
        canonical.starts_with(&root),
        "sandbox path {guest} escapes /home (symlink or traversal refused)"
    );
    let meta = std::fs::metadata(&canonical)
        .with_context(|| format!("cannot inspect sandbox file {guest}"))?;
    ensure!(meta.is_file(), "sandbox path {guest} is not a regular file");
    let normalized_guest = format!("/home/{}", relative.to_string_lossy().replace('\\', "/"));
    Ok((canonical, normalized_guest))
}

/// Resolve a writable destination strictly inside `home_dir`.
/// Creates missing parent directories inside `home_dir`, and refuses any symlink
/// component that escapes `home_dir` or any existing target symlink.
pub(crate) fn resolve_home_write(home_dir: &Path, guest: &str) -> Result<(PathBuf, String)> {
    let relative = parse_home_relative(guest)?;
    std::fs::create_dir_all(home_dir)
        .with_context(|| format!("create sandbox /home directory {}", home_dir.display()))?;
    let root = home_dir
        .canonicalize()
        .with_context(|| format!("canonicalize sandbox /home directory {}", home_dir.display()))?;
    let file_name = relative
        .file_name()
        .ok_or_else(|| anyhow!("sandbox path must name a file: {guest}"))?;
    let parent_rel = relative.parent().unwrap_or_else(|| Path::new(""));
    let mut current = root.clone();
    for component in parent_rel.components() {
        let Component::Normal(segment) = component else {
            bail!("sandbox path contains invalid parent component: {guest}");
        };
        current.push(segment);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let target = current.canonicalize().with_context(|| {
                        format!("sandbox path {guest} traverses a broken symlink")
                    })?;
                    ensure!(
                        target.starts_with(&root),
                        "sandbox path {guest} traverses a symlink outside /home"
                    );
                    ensure!(
                        target.is_dir(),
                        "sandbox path {guest} parent is not a directory"
                    );
                    current = target;
                } else {
                    ensure!(
                        meta.is_dir(),
                        "sandbox path {guest} parent is not a directory"
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&current)
                    .with_context(|| format!("create sandbox directory for {guest}"))?;
            }
            Err(error) => {
                return Err(error).with_context(|| format!("inspect sandbox parent for {guest}"));
            }
        }
    }
    let canonical_parent = current
        .canonicalize()
        .with_context(|| format!("canonicalize sandbox parent for {guest}"))?;
    ensure!(
        canonical_parent.starts_with(&root),
        "sandbox path {guest} escapes /home"
    );
    let destination = canonical_parent.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&destination) {
        ensure!(
            !meta.file_type().is_symlink(),
            "refusing to write through symlink at {guest}"
        );
        ensure!(
            meta.is_file(),
            "sandbox destination {guest} exists and is not a regular file"
        );
    }
    let normalized_guest = format!("/home/{}", relative.to_string_lossy().replace('\\', "/"));
    Ok((destination, normalized_guest))
}

/// Write bytes atomically into a validated `/home/...` destination.
pub(crate) fn write_home_file(home_dir: &Path, guest: &str, bytes: &[u8]) -> Result<String> {
    let (destination, normalized_guest) = resolve_home_write(home_dir, guest)?;
    let parent = destination
        .parent()
        .ok_or_else(|| anyhow!("sandbox path has no parent directory"))?;
    let tmp = parent.join(format!(
        ".shenko-tmp-{}",
        shenko_types::ids::EntityId::new()
    ));
    std::fs::write(&tmp, bytes)
        .with_context(|| format!("write temporary file for {normalized_guest}"))?;
    if let Err(error) = std::fs::rename(&tmp, &destination) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error).with_context(|| format!("move file into place at {normalized_guest}"));
    }
    Ok(normalized_guest)
}

/// Default sandbox screenshot path: `/home/.browser/screenshots/<ts>-<tab>.png`.
pub(crate) fn default_screenshot_guest_path(tab_id: &str) -> String {
    let ts = chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
    let safe_tab: String = tab_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(24)
        .collect();
    let safe_tab = if safe_tab.is_empty() {
        "tab".to_string()
    } else {
        safe_tab
    };
    format!("/home/{SCREENSHOTS_SUBDIR}/{ts}-{safe_tab}.png")
}

/// Managed per-profile download directory on the host, plus its sandbox `/home/...`
/// prefix when `home_dir` is configured.
pub(crate) fn profile_downloads_dir(
    browser_root: &Path,
    home_dir: Option<&Path>,
    profile_id: &str,
) -> (PathBuf, Option<String>) {
    match home_dir {
        Some(home) => (
            home.join(DOWNLOADS_SUBDIR).join(profile_id),
            Some(format!("/home/{DOWNLOADS_SUBDIR}/{profile_id}")),
        ),
        None => (browser_root.join("downloads").join(profile_id), None),
    }
}

/// Map a host path inside `home_dir` to its guest `/home/...` path.
pub(crate) fn host_to_sandbox_path(home_dir: &Path, host_path: &Path) -> Option<String> {
    let root = home_dir.canonicalize().ok()?;
    let canonical = host_path.canonicalize().ok()?;
    let rel = canonical.strip_prefix(&root).ok()?;
    Some(format!("/home/{}", rel.to_string_lossy().replace('\\', "/")))
}

/// Resolve a caller-provided URL for browser navigation.
///
/// Supports safe local `/home/...` previews in three spellings:
/// - `/home/cat96.svg`
/// - `shenko-home:///cat96.svg`
/// - `file:///home/cat96.svg`
///
/// Rejects traversal (`..`, `%2e%2e`), symlinks escaping `<data_dir>/home`,
/// non-file paths, and arbitrary `file://` URLs outside `/home/`.
pub(crate) fn resolve_navigation_url(home_dir: Option<&Path>, raw_url: &str) -> Result<String> {
    let trimmed = raw_url.trim();
    let path_and_suffix = if trimmed.starts_with("/home/") || trimmed == "/home" {
        trimmed.to_string()
    } else if let Some(rest) = strip_ascii_prefix(trimmed, "shenko-home://") {
        let after_host = rest.strip_prefix('/').ok_or_else(|| {
            anyhow!("shenko-home URL must use empty authority (shenko-home:///path): {trimmed}")
        })?;
        let suffix = after_host.strip_prefix("home/").unwrap_or(after_host);
        format!("/home/{suffix}")
    } else if let Some(rest) = strip_ascii_prefix(trimmed, "file://") {
        if let Some(p) = rest.strip_prefix("localhost/") {
            format!("/{p}")
        } else if rest.starts_with('/') {
            rest.to_string()
        } else {
            bail!("file:// URL with remote host is refused: {trimmed}");
        }
    } else {
        return Ok(trimmed.to_string());
    };

    let Some(home) = home_dir else {
        bail!("local /home file preview is unavailable: no sandbox /home directory is configured");
    };
    let (raw_path, suffix) = split_query_fragment(&path_and_suffix);
    let decoded_path = percent_decode(raw_path)?;
    ensure!(
        decoded_path.starts_with("/home/"),
        "local file preview is restricted strictly to /home/: {trimmed}"
    );
    let (canonical, _) = resolve_home_read(home, &decoded_path)?;
    Ok(format!("{}{suffix}", path_to_file_url(&canonical)?))
}

/// Rewrite a browser-reported `file://<canonical_home>/...` URL back to
/// `file:///home/...` so host filesystem paths stay inside the sandbox view.
pub(crate) fn redact_home_file_url(home_dir: Option<&Path>, url: &str) -> String {
    let Some(home) = home_dir else {
        return url.to_string();
    };
    let Some(rest) = strip_ascii_prefix(url, "file://") else {
        return url.to_string();
    };
    let (raw_path, suffix) = split_query_fragment(rest);
    let Ok(decoded) = percent_decode(raw_path) else {
        return url.to_string();
    };
    let Ok(root) = home.canonicalize() else {
        return url.to_string();
    };
    let path = Path::new(&decoded);
    let Ok(rel) = path.strip_prefix(&root) else {
        return url.to_string();
    };
    let encoded_rel = encode_url_path_segments(&Path::new("/home").join(rel));
    format!("file://{encoded_rel}{suffix}")
}

/// Infer a clean MIME type from file bytes and filename extension.
pub(crate) fn detect_mime(bytes: &[u8], filename: &str) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png";
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "image/jpeg";
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "image/gif";
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp";
    }
    if bytes.starts_with(b"%PDF-") {
        return "application/pdf";
    }
    if bytes.starts_with(b"PK\x03\x04") {
        return "application/zip";
    }
    let ext = Path::new(filename)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase());
    match ext.as_deref() {
        Some("svg") => "image/svg+xml",
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("js" | "mjs") => "application/javascript",
        Some("json") => "application/json",
        Some("csv") => "text/csv",
        Some("txt" | "md" | "log") => "text/plain",
        Some("xml") => "application/xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("pdf") => "application/pdf",
        Some("zip") => "application/zip",
        Some("gz") => "application/gzip",
        _ => "application/octet-stream",
    }
}

/// Whether a filename in the download directory is an in-progress partial file.
pub(crate) fn is_partial_download_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with('.')
        || lower.ends_with(".crdownload")
        || lower.ends_with(".part")
        || lower.ends_with(".tmp")
}

fn strip_ascii_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    if text.len() >= prefix.len()
        && text.is_char_boundary(prefix.len())
        && text[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&text[prefix.len()..])
    } else {
        None
    }
}

fn split_query_fragment(input: &str) -> (&str, &str) {
    match input.find(['?', '#']) {
        Some(index) => (&input[..index], &input[index..]),
        None => (input, ""),
    }
}

fn percent_decode(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            ensure!(i + 2 < bytes.len(), "malformed percent-encoding in URL path");
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).context("URL path is not valid UTF-8")
}

fn hex_val(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => bail!("invalid hex digit in percent-encoded URL"),
    }
}

fn path_to_file_url(path: &Path) -> Result<String> {
    ensure!(path.is_absolute(), "canonical path must be absolute");
    Ok(format!("file://{}", encode_url_path_segments(path)))
}

fn encode_url_path_segments(path: &Path) -> String {
    let mut encoded = String::new();
    for component in path.components() {
        match component {
            Component::RootDir => encoded.push('/'),
            Component::Normal(segment) => {
                if !encoded.ends_with('/') {
                    encoded.push('/');
                }
                for byte in segment.as_encoded_bytes() {
                    if byte.is_ascii_alphanumeric()
                        || matches!(byte, b'-' | b'_' | b'.' | b'~')
                    {
                        encoded.push(*byte as char);
                    } else {
                        use std::fmt::Write as _;
                        let _ = write!(encoded, "%{byte:02X}");
                    }
                }
            }
            _ => {}
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_types::ids::EntityId;

    #[test]
    fn home_preview_and_write_block_traversal_and_symlink_escape() {
        let dir = std::env::temp_dir().join(format!("shenko-browser-home-{}", EntityId::new()));
        let home = dir.join("home");
        std::fs::create_dir_all(home.join("sub")).unwrap();
        std::fs::write(home.join("cat96.svg"), b"<svg/>").unwrap();
        std::fs::write(home.join("sub/hello world.html"), b"<h1>hi</h1>").unwrap();
        std::fs::write(dir.join("secret.txt"), b"top-secret").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("secret.txt"), home.join("escape.svg")).unwrap();
            std::os::unix::fs::symlink(&dir, home.join("dir_escape")).unwrap();
        }

        // Valid previews in all 3 spellings resolve to canonical file:// URLs inside home.
        let url1 = resolve_navigation_url(Some(&home), "/home/cat96.svg").unwrap();
        let url2 = resolve_navigation_url(Some(&home), "shenko-home:///cat96.svg?v=1#top").unwrap();
        let url3 = resolve_navigation_url(Some(&home), "file:///home/sub/hello%20world.html").unwrap();
        assert!(url1.starts_with("file://") && url1.ends_with("/cat96.svg"), "{url1}");
        assert!(url2.ends_with("/cat96.svg?v=1#top"), "{url2}");
        assert!(url3.ends_with("/sub/hello%20world.html"), "{url3}");
        assert_eq!(redact_home_file_url(Some(&home), &url1), "file:///home/cat96.svg");
        assert_eq!(redact_home_file_url(Some(&home), &url2), "file:///home/cat96.svg?v=1#top");

        // Regular web URLs pass through unchanged.
        assert_eq!(
            resolve_navigation_url(Some(&home), "https://example.test/a?b=1").unwrap(),
            "https://example.test/a?b=1"
        );

        // Traversal, symlink escapes, non-/home file://, and directories are refused.
        for bad in [
            "/home/../secret.txt",
            "shenko-home:///../secret.txt",
            "file:///home/../secret.txt",
            "file:///home/%2e%2e/secret.txt",
            "file:///etc/passwd",
            "file://evil.example/home/cat96.svg",
            "shenko-home://evil/cat96.svg",
            "/home/sub",
            "/home/missing.svg",
        ] {
            assert!(resolve_navigation_url(Some(&home), bad).is_err(), "should reject {bad}");
        }
        #[cfg(unix)]
        {
            for bad in [
                "/home/escape.svg",
                "shenko-home:///escape.svg",
                "file:///home/escape.svg",
                "/home/dir_escape/secret.txt",
            ] {
                assert!(resolve_navigation_url(Some(&home), bad).is_err(), "should reject symlink {bad}");
            }
            // Write containment also refuses escaping symlinks and traversal.
            assert!(write_home_file(&home, "/home/escape.svg", b"x").is_err());
            assert!(write_home_file(&home, "/home/dir_escape/pwn.png", b"x").is_err());
        }
        assert!(write_home_file(&home, "/home/../pwn.png", b"x").is_err());
        assert!(write_home_file(&home, "/tmp/out.png", b"x").is_err());
        let saved = write_home_file(&home, "/home/.browser/screenshots/shot.png", b"\x89PNG").unwrap();
        assert_eq!(saved, "/home/.browser/screenshots/shot.png");
        assert_eq!(std::fs::read(home.join(".browser/screenshots/shot.png")).unwrap(), b"\x89PNG");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
