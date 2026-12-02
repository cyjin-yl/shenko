//! The Finder-like file view: every file system the subject can reach.
//!
//! Roots are facts, never guesses. The subject's WASM home and its other
//! declared mounts come from the validated startup closure. A mount's network
//! protocol (sshfs, NFS, SMB, a hypervisor shared folder) comes from the
//! host's own mount table for the mount's source. Other nodes come from this
//! node's sync-peer records, wired in by the runtime.
//!
//! Browsing walks from a directory capability admitted the way the guest's
//! preopens are (`OwnedDir`: per-component, no symlink following), so the
//! view can never reach outside a declared root through a link or a `..`.
//! The owner's view is read-only; writing is the subject's effect.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, Response, StatusCode, header},
    routing::get,
};
use serde::{Deserialize, Serialize};
use shenko_wasm::mount::{MountMode, MountSpec, OwnedDir};

/// What the runtime knows about another node this one syncs with.
#[derive(Debug, Clone, Serialize)]
pub struct FilePeer {
    pub node_id: String,
    pub ssh_target: String,
    pub workspaces: Vec<PathBuf>,
    pub remote_data_dir: PathBuf,
    /// When this node last confirmed the peer, if ever.
    pub confirmed_at: Option<String>,
    /// The last failure reaching it, if the most recent attempt failed.
    pub failure: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RootKind {
    /// The subject's own WASM home, `/home`.
    Home,
    /// Another mount the home manifest declares (`/memory`, workspaces…).
    Mount,
    /// A file system another node reaches.
    Node,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileRoot {
    pub id: String,
    pub label: String,
    pub kind: RootKind,
    /// `wasm_home`, `local`, `sshfs`, `nfs`, `smb`, `shared_folder`, `ssh`, or
    /// the host's own type name when it is none of these.
    pub protocol: String,
    /// The path the subject sees, for mounts; the remote path for nodes.
    pub guest_path: String,
    pub mode: Option<String>,
    pub writable: bool,
    /// Whether the owner can browse it from this page now.
    pub browsable: bool,
    /// Why it cannot be browsed, or what the view shows of it.
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileEntry {
    /// Lossless native component token; display names are never path authority.
    pub id: String,
    pub name: String,
    /// `dir`, `file`, `symlink` or `other`.
    pub kind: &'static str,
    pub bytes: u64,
    pub modified: Option<String>,
}

/// Immutable read-only capabilities captured by the normal startup, after
/// installation/home validation. No request reopens a manifest or host root.
pub struct FileMounts {
    mounts: Vec<FileMount>,
}

struct FileMount {
    spec: MountSpec,
    root: OwnedDir,
    protocol: String,
}

impl FileMounts {
    /// Call only with the same validated closure supplied to wasi.exec. Pin
    /// sources before publishing the UI; an admission failure aborts startup.
    /// COW roots expose only their base, without taking another writer claim.
    pub fn from_validated_startup(mounts: &[MountSpec]) -> anyhow::Result<Self> {
        let mut admitted = Vec::with_capacity(mounts.len());
        for spec in mounts {
            let root = OwnedDir::admit_absolute(&spec.source)?;
            let protocol = if spec.guest_path == "/home" {
                "wasm_home".to_owned()
            } else {
                host_fs_type(&spec.source).map_or_else(|| "local".to_owned(), |fs| protocol_for(&fs).to_owned())
            };
            admitted.push(FileMount { spec: spec.clone(), root, protocol });
        }
        admitted.sort_by(|a, b| (a.spec.guest_path != "/home", &a.spec.guest_path)
            .cmp(&(b.spec.guest_path != "/home", &b.spec.guest_path)));
        Ok(Self { mounts: admitted })
    }
}

/// The file-system type the host reports for the mount holding `path`, read
/// from `/proc/self/mountinfo` (longest matching mount point wins).
fn host_fs_type(path: &Path) -> Option<String> {
    let info = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let mut best: Option<(usize, String)> = None;
    for line in info.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        let (Some(point), Some(sep)) = (fields.get(4), fields.iter().position(|field| *field == "-")) else { continue };
        let point = unescape_mount_path(point);
        let Some(fs_type) = fields.get(sep + 1) else { continue };
        if path.starts_with(&point) && best.as_ref().is_none_or(|(len, _)| point.len() >= *len) {
            best = Some((point.len(), (*fs_type).to_owned()));
        }
    }
    best.map(|(_, fs_type)| fs_type)
}

fn unescape_mount_path(raw: &str) -> String {
    raw.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\")
}

/// Name the protocol behind a host file-system type.
pub fn protocol_for(fs_type: &str) -> &str {
    match fs_type {
        "fuse.sshfs" | "sshfs" => "sshfs",
        "nfs" | "nfs4" => "nfs",
        "cifs" | "smb3" | "smbfs" => "smb",
        "9p" | "virtiofs" | "vboxsf" | "vmhgfs" | "fuse.vmhgfs-fuse" | "prl_fs" | "fuse.osxfs" | "fakeowner" => "shared_folder",
        "ext2" | "ext3" | "ext4" | "xfs" | "btrfs" | "zfs" | "apfs" | "tmpfs" | "overlay" | "f2fs" | "bcachefs" => "local",
        other => other,
    }
}

fn mode_name(mode: &MountMode) -> &'static str {
    match mode {
        MountMode::ReadOnly => "read_only",
        MountMode::ReadWrite => "read_write",
        MountMode::CopyOnWrite => "copy_on_write",
    }
}

/// Every root this page can show, in sidebar order: home, other mounts, nodes.
pub fn roots(authority: &FileMounts, peers: &[FilePeer]) -> Vec<FileRoot> {
    let mut roots = Vec::new();
    for admitted in &authority.mounts {
        let mount = &admitted.spec;
        let home = mount.guest_path == "/home";
        roots.push(FileRoot {
            id: format!("mount:{}", mount.guest_path),
            label: mount.guest_path.trim_start_matches('/').to_owned(),
            kind: if home { RootKind::Home } else { RootKind::Mount },
            protocol: admitted.protocol.clone(),
            guest_path: mount.guest_path.clone(),
            mode: Some(mode_name(&mount.mode).to_owned()),
            writable: mount.writable,
            browsable: true,
            note: (mount.mode == MountMode::CopyOnWrite)
                .then(|| "COW 挂载：此处显示只读基底，不合成本分支的覆盖层".to_owned()),
        });
    }
    for peer in peers {
        for path in std::iter::once(peer.remote_data_dir.join("home")).chain(peer.workspaces.iter().cloned()) {
            roots.push(FileRoot {
                id: format!("node:{}:{}", peer.node_id, path.display()),
                label: format!("{} · {}", peer.ssh_target, path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()),
                kind: RootKind::Node,
                protocol: "ssh".to_owned(),
                guest_path: path.display().to_string(),
                mode: None,
                writable: false,
                browsable: false,
                note: Some(match (&peer.failure, &peer.confirmed_at) {
                    (Some(failure), _) => format!("最近一次连接失败：{failure}"),
                    (None, Some(at)) => format!("{at} 确认可达；从此页浏览其他节点的文件尚未接通"),
                    (None, None) => "尚未确认可达；从此页浏览其他节点的文件尚未接通".to_owned(),
                }),
            });
        }
    }
    roots
}

/// At most 256 entries are inspected and returned, plus one lookahead name.
/// This is a bounded, explicitly partial view, not a directory snapshot/page.
pub const MAX_LIST_ENTRIES: usize = 256;
pub const MAX_LIST_BYTES: usize = 256 * 1024;
const MAX_COMPONENT_BYTES: usize = 4096;
const MAX_PATH_BYTES: usize = 16 * 1024;

#[derive(Debug, Serialize)]
pub struct FileListing {
    pub entries: Vec<FileEntry>,
    pub truncated: bool,
}

/// Hex is an opaque native component identity, separate from its display.
fn native_id(name: &OsStr) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut id = String::with_capacity(name.as_bytes().len() * 2);
        for byte in name.as_bytes() {
            id.push(HEX[(byte >> 4) as usize] as char);
            id.push(HEX[(byte & 15) as usize] as char);
        }
        id
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut id = String::with_capacity(name.len() * 4);
        for unit in name.encode_wide() {
            for shift in [12, 8, 4, 0] {
                id.push(HEX[((unit >> shift) & 15) as usize] as char);
            }
        }
        id
    }
}

fn native_name(id: &str) -> Result<OsString, &'static str> {
    if id.is_empty() || id.len() > MAX_COMPONENT_BYTES * 2
        || !id.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) {
        return Err("文件名称标识无效");
    }
    #[cfg(unix)]
    let name = {
        use std::os::unix::ffi::OsStringExt;
        if !id.len().is_multiple_of(2) { return Err("文件名称标识无效"); }
        let bytes: Result<Vec<_>, _> = (0..id.len()).step_by(2)
            .map(|index| u8::from_str_radix(&id[index..index + 2], 16)).collect();
        let bytes = bytes.map_err(|_| "文件名称标识无效")?;
        if bytes.contains(&0) { return Err("文件名称标识无效"); }
        OsString::from_vec(bytes)
    };
    #[cfg(windows)]
    let name = {
        use std::os::windows::ffi::OsStringExt;
        if id.len() % 4 != 0 { return Err("文件名称标识无效"); }
        let units: Result<Vec<_>, _> = (0..id.len()).step_by(4)
            .map(|index| u16::from_str_radix(&id[index..index + 4], 16)).collect();
        let units = units.map_err(|_| "文件名称标识无效")?;
        if units.contains(&0) { return Err("文件名称标识无效"); }
        OsString::from_wide(&units)
    };
    let mut components = Path::new(&name).components();
    if !matches!(components.next(), Some(Component::Normal(part)) if part == name.as_os_str())
        || components.next().is_some() {
        return Err("路径只能是根之下的普通名称");
    }
    Ok(name)
}

/// A path is a sequence of native component tokens, never display labels.
fn relative(path: &str) -> Result<PathBuf, &'static str> {
    if path.len() > MAX_PATH_BYTES { return Err("文件路径过长"); }
    let mut out = PathBuf::new();
    if path.is_empty() { return Ok(out); }
    for component in path.split('/') {
        out.push(native_name(component)?);
    }
    Ok(out)
}

/// A bounded prefix in native enumeration order, displayed directories first.
/// No cursor is promised: re-reading a changing directory is not pagination.
pub fn list(authority: &FileMounts, root_id: &str, path: &str) -> Result<FileListing, String> {
    let guest = root_id.strip_prefix("mount:").ok_or("只能浏览本节点的挂载")?;
    let mount = authority.mounts.iter()
        .find(|mount| mount.spec.guest_path == guest)
        .ok_or("没有这个挂载")?;
    let rel = relative(path)?;
    let dir = OwnedDir::admit_relative(&mount.root, &rel).map_err(|error| error.to_string())?;
    let mut entries = Vec::new();
    let mut truncated = false;
    // Reserve framing overhead so the serialized successful response stays
    // below MAX_LIST_BYTES even when JSON must escape every display byte.
    let mut bytes = 1024;
    for entry in dir.dir().entries().map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        if entries.len() == MAX_LIST_ENTRIES { truncated = true; break; }
        let native = entry.file_name();
        if native.as_encoded_bytes().len() > MAX_COMPONENT_BYTES { truncated = true; break; }
        let id = native_id(&native);
        if id.len() > MAX_COMPONENT_BYTES * 2 { truncated = true; break; }
        let name = native.to_string_lossy().into_owned();
        let meta = entry.metadata().map_err(|error| error.to_string())?;
        let file_type = meta.file_type();
        let kind = if file_type.is_symlink() { "symlink" } else if file_type.is_dir() { "dir" } else if file_type.is_file() { "file" } else { "other" };
        let modified = meta.modified().ok().map(|time| chrono::DateTime::<chrono::Utc>::from(time.into_std()).to_rfc3339());
        let entry = FileEntry { id, name, kind, bytes: if kind == "file" { meta.len() } else { 0 }, modified };
        // Every UTF-8 byte needs at most six JSON bytes; fixed fields, size
        // and RFC3339 metadata fit in the remaining 256 bytes per entry.
        let size = 256 + entry.id.len() + entry.name.len() * 6;
        if bytes + size > MAX_LIST_BYTES { truncated = true; break; }
        bytes += size;
        entries.push(entry);
    }
    entries.sort_by(|a, b| (a.kind != "dir").cmp(&(b.kind != "dir"))
        .then_with(|| a.name.chars().flat_map(char::to_lowercase).cmp(b.name.chars().flat_map(char::to_lowercase)))
        .then_with(|| a.id.cmp(&b.id)));
    Ok(FileListing { entries, truncated })
}

/// Default bounded slice for quick previews (256 KiB).
pub const DEFAULT_PREVIEW_BYTES: u64 = 256 * 1024;
/// Hard per-response cap (4 MiB) so a single preview/range read stays bounded.
pub const MAX_PREVIEW_CHUNK_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug)]
pub struct FileContentSlice {
    pub bytes: Vec<u8>,
    pub total_bytes: u64,
    pub start: u64,
    pub end_inclusive: Option<u64>,
    pub truncated: bool,
    pub detected_mime: String,
    pub serve_content_type: String,
    pub inline: bool,
}

#[derive(Debug)]
pub enum FileReadError {
    NotFound(String),
    Forbidden(String),
    Invalid(String),
    RangeNotSatisfiable { total: u64 },
}

fn split_parent_and_leaf(path: &str) -> Result<(PathBuf, OsString), &'static str> {
    if path.is_empty() {
        return Err("文件路径不能为空");
    }
    if path.len() > MAX_PATH_BYTES {
        return Err("文件路径过长");
    }
    let parts: Vec<&str> = path.split('/').collect();
    let (leaf_id, parent_ids) = parts.split_last().ok_or("文件路径不能为空")?;
    let mut parent = PathBuf::new();
    for component in parent_ids {
        parent.push(native_name(component)?);
    }
    let leaf = native_name(leaf_id)?;
    Ok((parent, leaf))
}

/// Sniff MIME conservatively from header bytes + filename extension.
/// Never returns an active document MIME (HTML/SVG) as an inline browser type.
pub fn detect_mime(name: &str, head: &[u8]) -> (String, String, bool) {
    if head.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return ("image/png".into(), "image/png".into(), true);
    }
    if head.starts_with(&[0xff, 0xd8, 0xff]) {
        return ("image/jpeg".into(), "image/jpeg".into(), true);
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return ("image/gif".into(), "image/gif".into(), true);
    }
    if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return ("image/webp".into(), "image/webp".into(), true);
    }
    if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        return ("audio/wav".into(), "audio/wav".into(), true);
    }
    if head.starts_with(b"fLaC") {
        return ("audio/flac".into(), "audio/flac".into(), true);
    }
    if head.starts_with(b"OggS") {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".ogv") {
            return ("video/ogg".into(), "video/ogg".into(), true);
        }
        return ("audio/ogg".into(), "audio/ogg".into(), true);
    }
    if head.starts_with(b"ID3") || (head.len() >= 2 && head[0] == 0xff && (head[1] & 0xe0) == 0xe0) {
        return ("audio/mpeg".into(), "audio/mpeg".into(), true);
    }
    if head.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".weba") || lower.ends_with(".mka") {
            return ("audio/webm".into(), "audio/webm".into(), true);
        }
        return ("video/webm".into(), "video/webm".into(), true);
    }
    if head.len() >= 12 && &head[4..8] == b"ftyp" {
        let brand = &head[8..12];
        if brand == b"avif" || brand == b"avis" {
            return ("image/avif".into(), "image/avif".into(), true);
        }
        let lower = name.to_ascii_lowercase();
        if brand == b"M4A " || lower.ends_with(".m4a") {
            return ("audio/mp4".into(), "audio/mp4".into(), true);
        }
        return ("video/mp4".into(), "video/mp4".into(), true);
    }
    if head.starts_with(b"%PDF-") {
        return ("application/pdf".into(), "application/octet-stream".into(), false);
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let ext_mime = match ext.as_deref() {
        Some("md" | "markdown") => Some("text/markdown"),
        Some("json") => Some("application/json"),
        Some("toml") => Some("application/toml"),
        Some("yaml" | "yml") => Some("application/yaml"),
        Some("rs" | "ts" | "tsx" | "js" | "mjs" | "cjs" | "jsx" | "py" | "sh" | "bash"
            | "zsh" | "c" | "h" | "cc" | "cpp" | "hpp" | "go" | "java" | "kt" | "css"
            | "sql" | "xml" | "ini" | "cfg" | "conf" | "env" | "txt" | "log" | "csv"
            | "html" | "htm" | "svg") => Some("text/plain"),
        Some("mp3") => return ("audio/mpeg".into(), "audio/mpeg".into(), true),
        Some("wav") => return ("audio/wav".into(), "audio/wav".into(), true),
        Some("ogg" | "opus") => return ("audio/ogg".into(), "audio/ogg".into(), true),
        Some("flac") => return ("audio/flac".into(), "audio/flac".into(), true),
        Some("m4a") => return ("audio/mp4".into(), "audio/mp4".into(), true),
        Some("mp4" | "m4v" | "mov") => return ("video/mp4".into(), "video/mp4".into(), true),
        Some("webm") => return ("video/webm".into(), "video/webm".into(), true),
        Some("png") => return ("image/png".into(), "image/png".into(), true),
        Some("jpg" | "jpeg") => return ("image/jpeg".into(), "image/jpeg".into(), true),
        Some("gif") => return ("image/gif".into(), "image/gif".into(), true),
        Some("webp") => return ("image/webp".into(), "image/webp".into(), true),
        Some("avif") => return ("image/avif".into(), "image/avif".into(), true),
        _ => None,
    };
    let looks_text = !head.contains(&0)
        && (head.is_empty() || std::str::from_utf8(head).is_ok() || {
            // Trim trailing incomplete UTF-8 multi-byte sequence at sniff boundary.
            let mut end = head.len();
            while end > 0 && end + 4 > head.len() && (head[end - 1] & 0xc0) == 0x80 {
                end -= 1;
            }
            end > 0 && std::str::from_utf8(&head[..end - 1]).is_ok()
        });
    if let Some(mime) = ext_mime
        && looks_text
    {
        return (mime.into(), "text/plain; charset=utf-8".into(), true);
    }
    if looks_text {
        return ("text/plain".into(), "text/plain; charset=utf-8".into(), true);
    }
    ("application/octet-stream".into(), "application/octet-stream".into(), false)
}

fn parse_single_byte_range(header_value: &str, total: u64) -> Result<(u64, u64), FileReadError> {
    let spec = header_value
        .strip_prefix("bytes=")
        .ok_or_else(|| FileReadError::Invalid("unsupported Range unit".into()))?;
    if spec.contains(',') {
        return Err(FileReadError::Invalid("multi-range requests are not supported".into()));
    }
    let (start_s, end_s) = spec
        .split_once('-')
        .ok_or_else(|| FileReadError::Invalid("malformed Range header".into()))?;
    if total == 0 {
        return Err(FileReadError::RangeNotSatisfiable { total: 0 });
    }
    if start_s.is_empty() {
        let suffix: u64 = end_s
            .parse()
            .map_err(|_| FileReadError::Invalid("invalid suffix Range".into()))?;
        if suffix == 0 {
            return Err(FileReadError::RangeNotSatisfiable { total });
        }
        let start = total.saturating_sub(suffix);
        return Ok((start, total - 1));
    }
    let start: u64 = start_s
        .parse()
        .map_err(|_| FileReadError::Invalid("invalid Range start".into()))?;
    if start >= total {
        return Err(FileReadError::RangeNotSatisfiable { total });
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        let parsed: u64 = end_s
            .parse()
            .map_err(|_| FileReadError::Invalid("invalid Range end".into()))?;
        if parsed < start {
            return Err(FileReadError::RangeNotSatisfiable { total });
        }
        parsed.min(total - 1)
    };
    Ok((start, end))
}

/// Bounded read-only content slice from an admitted mount, never following symlinks.
pub fn read_file_range(
    authority: &FileMounts,
    root_id: &str,
    path: &str,
    range_header: Option<&str>,
    max_bytes: Option<u64>,
) -> Result<FileContentSlice, FileReadError> {
    let guest = root_id
        .strip_prefix("mount:")
        .ok_or_else(|| FileReadError::Forbidden("只能读取本节点的挂载".into()))?;
    let mount = authority
        .mounts
        .iter()
        .find(|mount| mount.spec.guest_path == guest)
        .ok_or_else(|| FileReadError::NotFound("没有这个挂载".into()))?;
    let (parent_rel, leaf) = split_parent_and_leaf(path).map_err(|e| FileReadError::Invalid(e.into()))?;
    let parent_dir = OwnedDir::admit_relative(&mount.root, &parent_rel)
        .map_err(|error| FileReadError::Forbidden(error.to_string()))?;
    let sym_meta = parent_dir
        .dir()
        .symlink_metadata(&leaf)
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => FileReadError::NotFound("文件不存在".into()),
            _ => FileReadError::Forbidden(error.to_string()),
        })?;
    if sym_meta.file_type().is_symlink() {
        return Err(FileReadError::Forbidden("不跟随符号链接".into()));
    }
    if !sym_meta.file_type().is_file() {
        return Err(FileReadError::Invalid("只能预览普通文件".into()));
    }
    let mut opts = cap_std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = parent_dir
        .dir()
        .open_with(&leaf, &opts)
        .map_err(|error| FileReadError::Forbidden(error.to_string()))?;
    let meta = file
        .metadata()
        .map_err(|error| FileReadError::Forbidden(error.to_string()))?;
    if !meta.is_file() {
        return Err(FileReadError::Invalid("只能预览普通文件".into()));
    }
    let total_bytes = meta.len();
    let mut sniff = [0u8; 512];
    let sniff_n = file
        .read(&mut sniff)
        .map_err(|error| FileReadError::Forbidden(error.to_string()))?;
    let display_name = leaf.to_string_lossy();
    let (detected_mime, serve_content_type, inline) = detect_mime(&display_name, &sniff[..sniff_n]);

    let (start, want_len) = if let Some(range) = range_header {
        let (r_start, r_end) = parse_single_byte_range(range, total_bytes)?;
        let span = (r_end - r_start).saturating_add(1).min(MAX_PREVIEW_CHUNK_BYTES);
        (r_start, span)
    } else {
        let cap = max_bytes
            .unwrap_or(DEFAULT_PREVIEW_BYTES)
            .clamp(1, MAX_PREVIEW_CHUNK_BYTES);
        (0u64, total_bytes.min(cap))
    };

    file.seek(SeekFrom::Start(start))
        .map_err(|error| FileReadError::Forbidden(error.to_string()))?;
    let mut buf = Vec::with_capacity(want_len as usize);
    (&mut file)
        .take(want_len)
        .read_to_end(&mut buf)
        .map_err(|error| FileReadError::Forbidden(error.to_string()))?;
    let actual_len = buf.len() as u64;
    let end_inclusive = (actual_len > 0).then(|| start + actual_len - 1);
    let truncated = start.saturating_add(actual_len) < total_bytes;
    Ok(FileContentSlice {
        bytes: buf,
        total_bytes,
        start,
        end_inclusive,
        truncated,
        detected_mime,
        serve_content_type,
        inline,
    })
}

#[derive(Deserialize)]
struct FileContentQuery {
    root: String,
    path: String,
    max_bytes: Option<u64>,
}

/// Mount bounded read-only file preview route (`/api/files/content`) separately
/// from `api::router` so file-preview endpoints stay self-contained in `files.rs`.
pub fn router(mounts: Option<Arc<FileMounts>>) -> Router {
    Router::new()
        .route("/api/files/content", get(file_content_handler))
        .with_state(mounts)
}

use axum::response::IntoResponse;

fn plain_response(status: StatusCode, body: impl Into<Body>) -> Response<Body> {
    (status, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], body.into()).into_response()
}

async fn file_content_handler(
    State(mounts): State<Option<Arc<FileMounts>>>,
    Query(query): Query<FileContentQuery>,
    headers: HeaderMap,
) -> Response<Body> {
    let Some(mounts) = mounts else {
        return plain_response(StatusCode::SERVICE_UNAVAILABLE, "运行时未提供已准入的文件系统");
    };
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned);
    let is_range = range.is_some();
    let result = tokio::task::spawn_blocking(move || {
        read_file_range(&mounts, &query.root, &query.path, range.as_deref(), query.max_bytes)
    })
    .await;
    match result {
        Ok(Ok(slice)) => {
            let status = if is_range && slice.end_inclusive.is_some() {
                StatusCode::PARTIAL_CONTENT
            } else {
                StatusCode::OK
            };
            let mut builder = Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, slice.serve_content_type)
                .header(header::CONTENT_LENGTH, slice.bytes.len().to_string())
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CACHE_CONTROL, "no-store")
                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                .header(header::CONTENT_SECURITY_POLICY, "sandbox; default-src 'none'")
                .header(
                    header::CONTENT_DISPOSITION,
                    if slice.inline { "inline" } else { "attachment" },
                )
                .header("x-file-total-bytes", slice.total_bytes.to_string())
                .header("x-file-truncated", if slice.truncated { "true" } else { "false" })
                .header("x-detected-mime", slice.detected_mime);
            if let (true, Some(end)) = (is_range, slice.end_inclusive) {
                builder = builder.header(
                    header::CONTENT_RANGE,
                    format!("bytes {}-{}/{}", slice.start, end, slice.total_bytes),
                );
            }
            builder
                .body(Body::from(slice.bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Ok(Err(FileReadError::NotFound(msg))) => plain_response(StatusCode::NOT_FOUND, msg),
        Ok(Err(FileReadError::Forbidden(msg))) => plain_response(StatusCode::FORBIDDEN, msg),
        Ok(Err(FileReadError::Invalid(msg))) => plain_response(StatusCode::BAD_REQUEST, msg),
        Ok(Err(FileReadError::RangeNotSatisfiable { total })) => (
            StatusCode::RANGE_NOT_SATISFIABLE,
            [(header::CONTENT_RANGE, format!("bytes */{total}"))],
            Body::empty(),
        )
            .into_response(),
        Err(error) => plain_response(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("shenko-files-{}", shenko_types::ids::EntityId::new()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    fn authority(home: &Path) -> FileMounts {
        FileMounts::from_validated_startup(&[MountSpec::new(
            home.to_path_buf(), "/home", MountMode::ReadWrite, true, false,
        )]).unwrap()
    }

    #[test]
    fn browsing_stays_inside_the_root_and_names_protocols_from_the_mount_table() {
        let dir = fixture();
        let home = dir.join("home");
        std::fs::create_dir_all(home.join("notes")).unwrap();
        std::fs::write(home.join("notes/a.md"), "# a").unwrap();
        std::fs::write(dir.join("outside.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(dir.join("outside.txt"), home.join("escape")).unwrap();
        std::os::unix::fs::symlink(&dir, home.join("up")).unwrap();
        std::fs::write(dir.join("home-manifest.json"), serde_json::json!({
            "mounts": [{"source": home, "guest_path": "/home", "mode": "read_write", "persistent": true, "versioned": false}]
        }).to_string()).unwrap();

        let admitted = authority(&home);
        let root = &roots(&admitted, &[])[0];
        assert_eq!((root.kind.clone(), root.protocol.as_str()), (RootKind::Home, "wasm_home"));
        let top = list(&admitted, "mount:/home", "").unwrap();
        assert!(!top.truncated);
        let names: Vec<_> = top.entries.iter().map(|entry| (entry.name.as_str(), entry.kind)).collect();
        assert_eq!(names, [("notes", "dir"), ("escape", "symlink"), ("up", "symlink")]);
        assert_eq!(list(&admitted, "mount:/home", &native_id(OsStr::new("notes"))).unwrap().entries[0].name, "a.md");
        assert!(list(&admitted, "mount:/home", "../").is_err(), "a parent component is refused");
        for name in [".", "..", "/", "notes/../", "\0"] {
            assert!(list(&admitted, "mount:/home", &native_id(OsStr::new(name))).is_err());
        }
        assert!(list(&admitted, "mount:/home", &native_id(OsStr::new("up"))).is_err(), "a symlinked directory is not followed");
        let file_path = ["notes", "a.md"].map(|name| native_id(OsStr::new(name))).join("/");
        let error = list(&admitted, "mount:/home", &file_path).unwrap_err();
        assert!(error.contains("is not a directory"), "{error}");
        assert_eq!((protocol_for("fuse.sshfs"), protocol_for("nfs4"), protocol_for("cifs"), protocol_for("virtiofs")),
            ("sshfs", "nfs", "smb", "shared_folder"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn startup_capability_survives_manifest_and_source_path_replacement() {
        let dir = fixture();
        let home = dir.join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("admitted"), "original").unwrap();
        let admitted = authority(&home);
        let pinned = dir.join("pinned");
        std::fs::rename(&home, &pinned).unwrap();
        let foreign = dir.join("foreign");
        std::fs::create_dir(&foreign).unwrap();
        std::fs::write(foreign.join("foreign-only"), "outside").unwrap();
        std::os::unix::fs::symlink(&foreign, &home).unwrap();
        std::fs::write(dir.join("home-manifest.json"), serde_json::json!({
            "mounts": [{"source": foreign, "guest_path": "/home", "mode": "read_write", "persistent": true, "versioned": false}]
        }).to_string()).unwrap();
        assert_eq!(roots(&admitted, &[])[0].id, "mount:/home");
        let listing = list(&admitted, "mount:/home", "").unwrap();
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(listing.entries[0].name, "admitted");
        assert!(!listing.truncated);
        assert!(FileMounts::from_validated_startup(&[MountSpec::new(
            home, "/home", MountMode::ReadOnly, true, false,
        )]).is_err(), "a new admission must refuse the substituted symlink");
        drop(admitted);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bounded_listings_round_trip_native_names_without_display_collisions() {
        use std::os::unix::ffi::OsStringExt;
        let dir = fixture();
        let home = dir.join("home");
        std::fs::create_dir(&home).unwrap();
        let names = [OsString::from_vec(vec![0xff]), OsString::from_vec(vec![0xfe]), OsString::from("\u{fffd}")];
        for (index, name) in names.iter().enumerate() {
            std::fs::create_dir(home.join(name)).unwrap();
            std::fs::write(home.join(name).join(format!("marker-{index}")), "").unwrap();
        }
        let admitted = authority(&home);
        let listing = list(&admitted, "mount:/home", "").unwrap();
        assert_eq!(listing.entries.len(), 3);
        assert!(listing.entries.iter().all(|entry| entry.name == "\u{fffd}"));
        for (index, name) in names.iter().enumerate() {
            let id = native_id(name);
            assert_eq!(listing.entries.iter().filter(|entry| entry.id == id).count(), 1);
            assert_eq!(native_name(&id).unwrap(), *name);
            assert_eq!(list(&admitted, "mount:/home", &id).unwrap().entries[0].name, format!("marker-{index}"));
        }
        std::fs::create_dir(home.join("empty")).unwrap();
        let empty = list(&admitted, "mount:/home", &native_id(OsStr::new("empty"))).unwrap();
        assert!(empty.entries.is_empty() && !empty.truncated);
        let large = home.join("large");
        std::fs::create_dir(&large).unwrap();
        for index in 0..MAX_LIST_ENTRIES { std::fs::write(large.join(format!("{index:04}")), "").unwrap(); }
        let path = native_id(OsStr::new("large"));
        let exact = list(&admitted, "mount:/home", &path).unwrap();
        assert_eq!(exact.entries.len(), MAX_LIST_ENTRIES);
        assert!(!exact.truncated);
        std::fs::write(large.join("extra"), "").unwrap();
        let over = list(&admitted, "mount:/home", &path).unwrap();
        assert_eq!(over.entries.len(), MAX_LIST_ENTRIES);
        assert!(over.truncated);
        let escaped = home.join("escaped");
        std::fs::create_dir(&escaped).unwrap();
        for index in 0..180 { std::fs::write(escaped.join(format!("{index:04}-{}", "\"".repeat(230))), "").unwrap(); }
        let budget = list(&admitted, "mount:/home", &native_id(OsStr::new("escaped"))).unwrap();
        assert!(budget.truncated && !budget.entries.is_empty() && budget.entries.len() < MAX_LIST_ENTRIES);
        let encoded = serde_json::to_vec(&serde_json::json!({
            "available": true, "entries": budget.entries, "truncated": budget.truncated,
        })).unwrap();
        assert!(encoded.len() <= MAX_LIST_BYTES);
        drop(admitted);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_file_range_enforces_mount_boundary_refuses_symlinks_and_supports_ranges() {
        let dir = fixture();
        let home = dir.join("home");
        std::fs::create_dir_all(home.join("media")).unwrap();
        std::fs::write(home.join("hello.md"), "# Shenko\nhello world\n").unwrap();
        std::fs::write(home.join("media/page.html"), "<script>alert(1)</script>").unwrap();
        std::fs::write(home.join("media/pic.png"), b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
        std::fs::write(dir.join("secret.txt"), "outside").unwrap();
        std::os::unix::fs::symlink(dir.join("secret.txt"), home.join("link.txt")).unwrap();
        let admitted = authority(&home);

        // Bounded text read + truncation flag
        let md_path = native_id(OsStr::new("hello.md"));
        let slice = read_file_range(&admitted, "mount:/home", &md_path, None, Some(8)).unwrap();
        assert_eq!(slice.bytes, b"# Shenko");
        assert_eq!(slice.total_bytes, 21);
        assert!(slice.truncated);
        assert_eq!(slice.detected_mime, "text/markdown");
        assert_eq!(slice.serve_content_type, "text/plain; charset=utf-8");

        // HTTP Range read for media streaming
        let ranged = read_file_range(&admitted, "mount:/home", &md_path, Some("bytes=9-13"), None).unwrap();
        assert_eq!(ranged.bytes, b"hello");
        assert_eq!(ranged.start, 9);
        assert_eq!(ranged.end_inclusive, Some(13));
        assert!(ranged.truncated);

        // Active HTML is never served as text/html
        let html_path = ["media", "page.html"].map(|s| native_id(OsStr::new(s))).join("/");
        let html = read_file_range(&admitted, "mount:/home", &html_path, None, None).unwrap();
        assert_eq!(html.serve_content_type, "text/plain; charset=utf-8");

        // Raster image magic sniff
        let png_path = ["media", "pic.png"].map(|s| native_id(OsStr::new(s))).join("/");
        let png = read_file_range(&admitted, "mount:/home", &png_path, None, None).unwrap();
        assert_eq!(png.detected_mime, "image/png");
        assert!(png.inline);

        // Symlink and directory reads refused
        let link_path = native_id(OsStr::new("link.txt"));
        assert!(matches!(read_file_range(&admitted, "mount:/home", &link_path, None, None), Err(FileReadError::Forbidden(_))));
        let dir_path = native_id(OsStr::new("media"));
        assert!(matches!(read_file_range(&admitted, "mount:/home", &dir_path, None, None), Err(FileReadError::Invalid(_))));
        drop(admitted);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
