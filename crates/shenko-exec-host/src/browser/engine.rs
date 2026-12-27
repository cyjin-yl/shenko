//! Engine discovery and process launch for the native browser provider.
//!
//! The browser is a real engine that is already on this node. This module
//! never downloads one and never fabricates one: it takes the engine an
//! enabled plugin announces, or an installed browser at a pinned set of
//! locations, probes the real binary, and reports a typed-unavailable result
//! naming exactly what is missing. A plugin downloads its own engine.
//!
//! The default route is virtual-headed (a real headful browser on a virtual
//! X display, so a human can attach to the same live session). True headless
//! stays available as an explicit option. A node with no display capability
//! is reported as such — not silently converted into "headed on nothing".
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

use super::protocol::{BrowserProtocol, RestoreCoverage};
use super::protocol_bidi::BidiClient;
use super::protocol_cdp::CdpClient;

/// How long the engine may take to expose its control endpoint.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an engine version probe may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineFamily {
    /// Chromium family: CDP.
    Chromium,
    /// Firefox family: WebDriver BiDi.
    Firefox,
}

impl EngineFamily {
    pub fn as_str(&self) -> &'static str {
        match self {
            EngineFamily::Chromium => "chromium",
            EngineFamily::Firefox => "firefox",
        }
    }
}

/// A real installed browser binary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineSpec {
    /// The path of the binary that was actually executed.
    pub path: PathBuf,
    /// The binary's own file name, used as the engine name.
    pub name: String,
    pub family: EngineFamily,
    /// The version string the binary itself printed.
    pub version: String,
    /// Environment variables the engine is started with, from its plugin.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl EngineSpec {
    /// Whether a caller means this engine by a program name or a path. The
    /// program of an engine called `x` can be named `x-bin`.
    fn is_called(&self, program: &str) -> bool {
        Path::new(program) == self.path || program == self.name || Some(program) == self.name.strip_suffix("-bin")
    }

    pub fn describe(&self) -> String {
        format!("{} {} ({})", self.name, self.version, self.path.display())
    }
}

/// The session's display mode. `virtual_headed` is a real headful browser on
/// a virtual X display; it is NOT true headless.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    VirtualHeaded,
    Headless,
}

impl SessionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionMode::VirtualHeaded => "virtual_headed",
            SessionMode::Headless => "headless",
        }
    }
}

/// The schema of the file in which a plugin announces the engine it supplies.
const ENGINE_FILE_SCHEMA: &str = "shenko.browser-engine.v1";

/// The engine an enabled plugin has ready. The plugin replaces this file in
/// one step, and keeps the program it names while a browser runs from it.
#[derive(Deserialize)]
struct EngineFile {
    schema: String,
    family: EngineFamily,
    program: PathBuf,
    version: String,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

/// Read one announcement and probe the program it names.
async fn supplied_engine(path: &Path) -> Result<EngineSpec> {
    let text = std::fs::read(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => anyhow!("its engine is not ready yet"),
        _ => anyhow!("its engine file cannot be read: {error}"),
    })?;
    let file: EngineFile = serde_json::from_slice(&text).context("its engine file is not valid")?;
    if file.schema != ENGINE_FILE_SCHEMA {
        bail!("its engine file has the unknown schema {}", file.schema);
    }
    let version = probe_version(&file.program, &file.env).await;
    if version == "unknown" {
        bail!("its engine {} {} does not start", file.version, file.program.display());
    }
    Ok(EngineSpec {
        name: program_name(&file.program),
        path: file.program,
        family: file.family,
        version,
        env: file.env,
    })
}

/// The pinned candidate locations of installed browsers.
fn chromium_candidates() -> Vec<PathBuf> {
    let names = [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "chrome",
        "microsoft-edge",
        "brave-browser",
    ];
    let mut paths = Vec::new();
    for name in names {
        paths.push(PathBuf::from("/usr/bin").join(name));
        paths.push(PathBuf::from("/usr/local/bin").join(name));
        paths.push(PathBuf::from("/snap/bin").join(name));
        paths.push(PathBuf::from("/opt/google/chrome").join(name));
        paths.push(PathBuf::from("/opt/chromium").join(name));
        if let Ok(path) = which(name) {
            paths.push(path);
        }
    }
    paths
}

fn firefox_candidates() -> Vec<PathBuf> {
    let names = ["firefox", "firefox-esr", "camoucat", "camoucat-bin", "camoufox", "camoufox-bin"];
    let mut paths = Vec::new();
    for name in names {
        paths.push(PathBuf::from("/usr/bin").join(name));
        paths.push(PathBuf::from("/usr/local/bin").join(name));
        paths.push(PathBuf::from("/snap/bin").join(name));
        paths.push(PathBuf::from("/opt/camoucat").join(name));
        paths.push(PathBuf::from("/opt/camoufox").join(name));
        if let Ok(path) = which(name) {
            paths.push(path);
        }
    }
    paths.push(PathBuf::from("/usr/lib/firefox/firefox"));
    paths
}

/// Resolve a program name through `PATH`.
fn which(name: &str) -> Result<PathBuf> {
    let path = std::env::var_os("PATH").ok_or_else(|| anyhow!("PATH is not set"))?;
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(anyhow!("{name} is not on PATH"))
}

/// The version a program reports, or "unknown" when it fails or does not
/// answer in time.
async fn probe_version(path: &Path, env: &BTreeMap<String, String>) -> String {
    let output = tokio::time::timeout(
        PROBE_TIMEOUT,
        Command::new(path).envs(env).arg("--version").stdin(Stdio::null()).kill_on_drop(true).output(),
    )
    .await;
    match output {
        Ok(Ok(output)) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            let text = if text.trim().is_empty() {
                String::from_utf8_lossy(&output.stderr).to_string()
            } else {
                text.to_string()
            };
            text.lines()
                .next()
                .unwrap_or_default()
                .trim()
                .to_string()
        }
        _ => "unknown".into(),
    }
}

/// What a caller or the node's configuration asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum EngineChoice {
    /// No preference.
    Any,
    Family(EngineFamily),
    /// A program name or a path.
    Program(String),
}

impl EngineChoice {
    /// The first preference named by the request, then by the node's
    /// `SHENKO_BROWSER_ENGINE`. `auto` names none.
    pub fn from_preferences(requested: Option<&str>, configured: Option<&str>) -> Self {
        for preference in [requested, configured].into_iter().flatten().map(str::trim) {
            match preference.to_ascii_lowercase().as_str() {
                "" | "auto" => {}
                "chromium" => return Self::Family(EngineFamily::Chromium),
                "firefox" => return Self::Family(EngineFamily::Firefox),
                _ => return Self::Program(preference.into()),
            }
        }
        Self::Any
    }

    pub fn resolve(requested: Option<&str>) -> Self {
        Self::from_preferences(requested, std::env::var("SHENKO_BROWSER_ENGINE").ok().as_deref())
    }
}

/// The browser program a path names. A Playwright-style installation may be
/// named by its directory.
fn program_at(path: &Path) -> Option<PathBuf> {
    if path.is_dir() {
        return ["chrome-linux64/chrome", "chrome-linux/chrome", "chrome", "chromium", "firefox/firefox", "firefox"]
            .iter()
            .map(|inner| path.join(inner))
            .find(|inner| inner.is_file());
    }
    path.is_file().then(|| path.to_path_buf())
}

/// The engines a choice allows, preferred first, and why an engine that a
/// plugin should supply is not among them.
#[derive(Debug, Default)]
pub struct Discovery {
    pub engines: Vec<EngineSpec>,
    pub notes: Vec<String>,
}

/// Find the engines a choice allows: those of enabled plugins, whose
/// announcements are `supplied`, then the installed browsers. A named program
/// is the only engine considered, and a missing one is an error.
pub async fn discover(choice: &EngineChoice, supplied: &[PathBuf]) -> Result<Discovery> {
    let mut found = Discovery::default();
    for file in supplied {
        match supplied_engine(file).await {
            Ok(engine) => found.engines.push(engine),
            Err(error) => found.notes.push(format!("browser plugin {}: {error:#}", file.display())),
        }
    }
    if let EngineChoice::Program(program) = choice {
        found.engines.retain(|engine| engine.is_called(program));
        if !found.engines.is_empty() {
            return Ok(found);
        }
        let path = if program.contains('/') {
            program_at(Path::new(program))
        } else {
            which(program).ok().or_else(|| {
                chromium_candidates()
                    .into_iter()
                    .chain(firefox_candidates())
                    .find(|path| path.ends_with(program) && path.is_file())
            })
        };
        let path = path.ok_or_else(|| {
            anyhow!(
                "requested browser engine {program} is not a browser program on this node{}",
                found.notes.iter().map(|note| format!("; {note}")).collect::<String>()
            )
        })?;
        let version = probe_version(&path, &BTreeMap::new()).await;
        found.engines.push(EngineSpec {
            name: program_name(&path), family: family_for(&path), path, version, env: BTreeMap::new(),
        });
        return Ok(found);
    }
    if let EngineChoice::Family(wanted) = choice {
        found.engines.retain(|engine| engine.family == *wanted);
    }
    for (family, candidates) in [
        (EngineFamily::Chromium, chromium_candidates()),
        (EngineFamily::Firefox, firefox_candidates()),
    ] {
        if matches!(choice, EngineChoice::Family(wanted) if *wanted != family) {
            continue;
        }
        let mut seen = Vec::new();
        for candidate in candidates {
            // Links to one program are one engine. It is started by the found
            // path: a launcher may read the name it was called by.
            let Ok(program) = candidate.canonicalize() else { continue };
            if !program.is_file() || seen.contains(&program) {
                continue;
            }
            seen.push(program);
            let version = probe_version(&candidate, &BTreeMap::new()).await;
            if version == "unknown" {
                // A binary that cannot even report its version is not a
                // usable engine for this adapter.
                continue;
            }
            found.engines.push(EngineSpec {
                name: program_name(&candidate), path: candidate, family, version, env: BTreeMap::new(),
            });
        }
    }
    Ok(found)
}

fn program_name(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_default()
}

/// The protocol family of a named program.
fn family_for(path: &Path) -> EngineFamily {
    family_named(&program_name(path)).unwrap_or(EngineFamily::Chromium)
}

/// The protocol family an engine name says.
pub(super) fn family_named(name: &str) -> Option<EngineFamily> {
    let name = name.to_ascii_lowercase();
    if ["firefox", "camoucat", "camoufox"].iter().any(|part| name.contains(part)) {
        Some(EngineFamily::Firefox)
    } else if ["chrom", "edge", "brave"].iter().any(|part| name.contains(part)) {
        Some(EngineFamily::Chromium)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Virtual display
// ---------------------------------------------------------------------------

/// A virtual X display for a virtual-headed session.
pub struct VirtualDisplay {
    /// The display address handed to the browser (`DISPLAY=:99`).
    pub display: String,
    /// The shared display-domain id, in the same `x11/<endpoint>/root<hex>`
    /// shape the desktop provider uses, so both providers agree on which
    /// physical display a session owns.
    pub domain_id: Option<String>,
    child: Option<Child>,
}

impl Drop for VirtualDisplay {
    fn drop(&mut self) {
        // Xvfb removes its lock file and its socket when it is asked to stop,
        // not when it is killed. The runtime reaps the dropped child.
        if let Some(child) = self.child.as_mut() {
            terminate(child);
        }
    }
}

fn terminate(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id().and_then(|pid| rustix::process::Pid::from_raw(pid as i32)) {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
    }
    #[cfg(not(unix))]
    let _ = child.start_kill();
}

/// Whether a display number can be taken. The files of a server that died
/// without removing them are removed.
#[cfg(unix)]
async fn display_is_free(socket: &Path, lock: &Path) -> bool {
    let owner_alive = std::fs::read_to_string(lock)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .is_some_and(super::process_alive);
    if owner_alive { return false; }
    // 仅明确的无监听者或无套接字允许回收。队列已满、权限错误和超时都保留现场。
    match tokio::time::timeout(PROBE_TIMEOUT, tokio::net::UnixStream::connect(socket)).await {
        Ok(Err(error)) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => {}
        _ => return false,
    }
    for file in [socket, lock] {
        if file.exists() && std::fs::remove_file(file).is_err() {
            return false;
        }
    }
    true
}

#[cfg(not(unix))]
async fn display_is_free(socket: &Path, lock: &Path) -> bool {
    !socket.exists() && !lock.exists()
}

/// Acquire a display for a virtual-headed session.
///
/// An explicit `SHENKO_BROWSER_DISPLAY` is used as-is. Otherwise a private
/// Xvfb display is started. When neither is possible the caller is told
/// exactly which capability is missing instead of pretending to be headed.
pub async fn acquire_display() -> Result<VirtualDisplay> {
    if let Ok(explicit) = std::env::var("SHENKO_BROWSER_DISPLAY") {
        let explicit = explicit.trim().to_string();
        if !explicit.is_empty() {
            let domain_id = describe_display(&explicit).await.ok();
            return Ok(VirtualDisplay {
                display: explicit,
                domain_id,
                child: None,
            });
        }
    }
    let xvfb = which("Xvfb").map_err(|_| {
        anyhow!(
            "no display capability: Xvfb is not installed and SHENKO_BROWSER_DISPLAY is unset, \
             so a virtual-headed browser cannot be started (install Xvfb or use headless mode)"
        )
    })?;
    for number in 90..=140u16 {
        let socket = PathBuf::from(format!("/tmp/.X11-unix/X{number}"));
        let lock = PathBuf::from(format!("/tmp/.X{number}-lock"));
        if !display_is_free(&socket, &lock).await {
            continue;
        }
        let display = format!(":{number}");
        let child = Command::new(&xvfb)
            .arg(&display)
            .args(["-screen", "0", "1280x800x24", "-nolisten", "tcp", "-noreset"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("start Xvfb virtual display")?;
        // 先交给 Drop 管理，再等待服务就绪，外层 open 取消也能终止本次启动的 Xvfb。
        let mut handle = VirtualDisplay { display, domain_id: None, child: Some(child) };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            if socket.exists() {
                handle.domain_id = describe_display(&handle.display).await.ok();
                return Ok(handle);
            }
            if let Some(child) = &mut handle.child && let Ok(Some(status)) = child.try_wait() {
                bail!("Xvfb exited before the display {} became usable: {status}", handle.display);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    bail!("no free virtual display number was available for a virtual-headed session")
}

/// Read the real display endpoint and root window so the shared display
/// domain id matches the desktop provider's spelling.
#[cfg(unix)]
async fn describe_display(display: &str) -> Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;
    use x11rb::reexports::x11rb_protocol::{connect::Connect, parse_display::{ConnectAddress, parse_display}};
    use x11rb::rust_connection::DefaultStream;

    // 域 ID 只对可识别的 Unix 端点有定义。连接、发送和读完整个握手共用截止时间，
    // 取消时直接关闭套接字，不能把阻塞的 X11 读留在后台线程里。
    tokio::time::timeout(PROBE_TIMEOUT, async {
        let parsed = parse_display(Some(display))?;
        let path = parsed.connect_instruction().find_map(|address| match address {
            ConnectAddress::Socket(path) => Some(path),
            _ => None,
        }).context("no local X11 socket")?;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let stream = match UnixStream::connect(format!("\0{path}")).await {
            Ok(stream) => stream,
            Err(_) => UnixStream::connect(path).await?,
        };
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let stream = UnixStream::connect(path).await?;
        let socket = stream.into_std()?;
        let endpoint = display_endpoint_key(socket.peer_addr()?);
        let (_, (family, address)) = DefaultStream::from_unix_stream(socket.try_clone()?)?;
        let mut stream = UnixStream::from_std(socket)?;
        let (mut handshake, request) = tokio::task::spawn_blocking(move || {
            Connect::new(family, &address, parsed.display)
                .unwrap_or_else(|_| Connect::with_authorization(Vec::new(), Vec::new()))
        }).await?;
        stream.write_all(&request).await?;
        loop {
            let count = stream.read(handshake.buffer()).await?;
            if count == 0 { bail!("X11 socket closed during setup"); }
            if handshake.advance(count) { break; }
        }
        let setup = handshake.into_setup()?;
        let root = setup.roots.get(usize::from(parsed.screen)).context("missing X11 screen")?.root;
        Ok(format!("x11/{endpoint}/root{root:08x}"))
    }).await?
}

#[cfg(unix)]
fn display_endpoint_key(peer: std::os::unix::net::SocketAddr) -> String {
    use std::fmt::Write as _;
    use std::os::unix::ffi::OsStrExt;
    if let Some(path) = peer.as_pathname() {
        let mut key = String::from("unix:path:");
        for byte in path.as_os_str().as_bytes() {
            let _ = write!(key, "{byte:02x}");
        }
        return key;
    }
    format!("unix:{peer:?}")
}

#[cfg(not(unix))]
async fn describe_display(_display: &str) -> Result<String> {
    bail!("display endpoint inspection unsupported on this platform")
}

// ---------------------------------------------------------------------------
// Launch
// ---------------------------------------------------------------------------

/// A launched (or reattached) browser instance bound to its own protocol
/// client. `process` is `None` when the session reattached to an engine
/// process a previous provider run left running in this profile; a reattached
/// process is never killed on close.
pub struct Launched {
    pub protocol: Arc<dyn BrowserProtocol>,
    pub endpoint: String,
    pub product: String,
    pub process: Option<Child>,
    pub restore: RestoreCoverage,
}

/// Launch the engine against a real persistent profile directory.
pub async fn launch(
    engine: &EngineSpec,
    profile_dir: &Path,
    mode: SessionMode,
    display: Option<&VirtualDisplay>,
    download_dir: Option<&Path>,
) -> Result<Launched> {
    match engine.family {
        EngineFamily::Chromium => launch_chromium(engine, profile_dir, mode, display).await,
        EngineFamily::Firefox => launch_firefox(engine, profile_dir, mode, display, download_dir).await,
    }
}

async fn launch_chromium(
    engine: &EngineSpec,
    profile_dir: &Path,
    mode: SessionMode,
    display: Option<&VirtualDisplay>,
) -> Result<Launched> {
    // A still-running instance from the same profile (e.g. the provider
    // restarted but the browser outlived it) is reused instead of relaunched,
    // so provider crash recovery never re-executes anything the browser
    // already did.
    if let Some(reattached) = reattach_chromium(profile_dir).await? {
        return Ok(reattached);
    }
    // A port published by an earlier run would be read before the new one.
    let port_file = profile_dir.join("DevToolsActivePort");
    if let Err(error) = std::fs::remove_file(&port_file)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(anyhow!("cannot remove the stale {}: {error}", port_file.display()));
    }
    let mut command = Command::new(&engine.path);
    command
        .envs(&engine.env)
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        // Port 0 makes the browser pick a free port and publish it in
        // DevToolsActivePort; the port is then read from the file, never
        // guessed.
        .arg("--remote-debugging-port=0")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-background-networking")
        .arg("--disable-component-update")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if mode == SessionMode::Headless {
        command.arg("--headless=new");
    } else if let Some(display) = display {
        command.env("DISPLAY", &display.display);
    }
    let mut child = command.spawn().context("start chromium browser process")?;
    let messages = drain_stderr(&mut child, None);
    let deadline = tokio::time::Instant::now() + LAUNCH_TIMEOUT;
    let mut published = None;
    while tokio::time::Instant::now() < deadline {
        published = published_endpoint(&port_file);
        if published.is_some() {
            break;
        }
        if let Ok(Some(status)) = child.try_wait() {
            bail!("chromium exited before publishing its DevTools port: {status}{}", last_words(&messages).await);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let Some(endpoint) = published else {
        let _ = child.start_kill();
        bail!("chromium did not publish DevToolsActivePort within {}s{}", LAUNCH_TIMEOUT.as_secs(), last_words(&messages).await);
    };
    let protocol = match CdpClient::connect(endpoint.clone()).await {
        Ok(client) => client,
        Err(error) => {
            let _ = child.start_kill();
            return Err(error.context("attach to the chromium devtools endpoint"));
        }
    };
    let product = protocol.product();
    Ok(Launched {
        protocol: Arc::new(protocol),
        endpoint,
        product,
        process: Some(child),
        restore: RestoreCoverage::default(),
    })
}

/// The browser-level endpoint a chromium published in its profile: the port
/// it bound, and a path that is unique to one browser process.
fn published_endpoint(port_file: &Path) -> Option<String> {
    let content = std::fs::read_to_string(port_file).ok()?;
    let (port, path) = content.split_once('\n')?;
    let port = port.trim().parse::<u16>().ok()?;
    let path = path.trim();
    path.starts_with("/devtools/browser/").then(|| format!("ws://127.0.0.1:{port}{path}"))
}

/// Reattach to a chromium instance still serving the profile's published
/// endpoint. Returns `None` when there is none or it does not answer, so the
/// caller falls through to a real launch.
async fn reattach_chromium(profile_dir: &Path) -> Result<Option<Launched>> {
    let Some(endpoint) = published_endpoint(&profile_dir.join("DevToolsActivePort")) else {
        return Ok(None);
    };
    let Ok(protocol) = CdpClient::connect(endpoint.clone()).await else {
        return Ok(None);
    };
    let targets = protocol.list_tabs().await?;
    if targets.is_empty() {
        protocol.create_tab().await?;
    }
    tracing::info!(%endpoint, "reattached to an existing chromium instance for this profile");
    let product = format!("{} (reattached)", protocol.product());
    Ok(Some(Launched {
        protocol: Arc::new(protocol),
        endpoint,
        product,
        process: None,
        restore: RestoreCoverage::default(),
    }))
}

async fn launch_firefox(
    engine: &EngineSpec,
    profile_dir: &Path,
    mode: SessionMode,
    display: Option<&VirtualDisplay>,
    download_dir: Option<&Path>,
) -> Result<Launched> {
    // Firefox reads its profile preferences from user.js on every start.
    std::fs::create_dir_all(profile_dir).context("create firefox profile directory")?;
    let mut prefs = String::from(
        "user_pref(\"remote.active-protocols\", 1);\n\
         user_pref(\"browser.shell.checkDefaultBrowser\", false);\n\
         user_pref(\"browser.startup.homepage\", \"about:blank\");\n\
         user_pref(\"datareporting.policy.dataSubmissionEnabled\", false);\n\
         user_pref(\"toolkit.telemetry.enabled\", false);\n\
         user_pref(\"browser.tabs.warnOnClose\", false);\n\
         user_pref(\"app.update.auto\", false);\n",
    );
    if let Some(dir) = download_dir {
        let escaped = serde_json::to_string(&dir.to_string_lossy().as_ref())
            .unwrap_or_else(|_| "\"\"".into());
        prefs.push_str(&format!(
            "user_pref(\"browser.download.folderList\", 2);\n\
             user_pref(\"browser.download.dir\", {escaped});\n\
             user_pref(\"browser.download.useDownloadDir\", true);\n\
             user_pref(\"browser.download.manager.showWhenStarting\", false);\n\
             user_pref(\"browser.download.always_ask_before_handling_new_types\", false);\n\
             user_pref(\"browser.helperApps.alwaysAsk.force\", false);\n"
        ));
    }
    std::fs::write(profile_dir.join("user.js"), prefs).context("write firefox profile prefs")?;
    let port = reserve_loopback_port().await?;
    let mut command = Command::new(&engine.path);
    command
        .envs(&engine.env)
        .arg("--profile")
        .arg(profile_dir)
        .arg("--remote-debugging-port")
        .arg(port.to_string())
        .arg("--no-remote")
        // After a rollback an older engine opens a profile a newer one wrote.
        .arg("--allow-downgrade")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if mode == SessionMode::Headless {
        command.arg("--headless");
    } else if let Some(display) = display {
        command.env("DISPLAY", &display.display);
    }
    let mut child = command.spawn().context("start firefox browser process")?;
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let messages = drain_stderr(&mut child, Some(tx));
    let endpoint = match tokio::time::timeout(LAUNCH_TIMEOUT, rx).await {
        Ok(Ok(url)) => url,
        Ok(Err(_)) => {
            let _ = child.start_kill();
            bail!("firefox closed before publishing a WebDriver BiDi endpoint{}", last_words(&messages).await);
        }
        Err(_) => {
            let _ = child.start_kill();
            bail!(
                "firefox did not publish a WebDriver BiDi endpoint within {}s{}",
                LAUNCH_TIMEOUT.as_secs(),
                last_words(&messages).await
            );
        }
    };
    let product = format!("firefox-bidi {}", engine.version);
    let protocol = match BidiClient::connect(endpoint.clone(), product.clone()).await {
        Ok(client) => client,
        Err(error) => {
            let _ = child.start_kill();
            return Err(error.context("attach to the firefox BiDi endpoint"));
        }
    };
    Ok(Launched {
        protocol: Arc::new(protocol),
        endpoint,
        product,
        process: Some(child),
        restore: RestoreCoverage::default(),
    })
}

/// The last messages an engine wrote.
type EngineMessages = Arc<Mutex<String>>;

/// Read the engine's stderr until it ends, so a full pipe never stops the
/// engine. The last lines are kept for a launch failure; the first BiDi
/// endpoint goes to `endpoint`.
fn drain_stderr(child: &mut Child, mut endpoint: Option<tokio::sync::oneshot::Sender<String>>) -> EngineMessages {
    const KEPT: usize = 2048;
    let messages = EngineMessages::default();
    if let Some(stderr) = child.stderr.take() {
        let messages = Arc::clone(&messages);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr);
            let mut line = Vec::new();
            while lines.read_until(b'\n', &mut line).await.is_ok_and(|read| read > 0) {
                let text = String::from_utf8_lossy(&line);
                if let Some(url) = extract_bidi_url(&text)
                    && let Some(endpoint) = endpoint.take()
                {
                    let _ = endpoint.send(url);
                }
                let mut kept = messages.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                kept.push_str(&text);
                let start = kept.ceil_char_boundary(kept.len().saturating_sub(KEPT));
                kept.drain(..start);
                drop(kept);
                line.clear();
            }
        });
    }
    messages
}

/// What a failed engine said, as the end of an error text.
async fn last_words(messages: &EngineMessages) -> String {
    // The exit can be seen before the reader has read the last lines.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let text = messages.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match text.trim() {
        "" => String::new(),
        text => format!("; it wrote: {text}"),
    }
}

/// Extract the BiDi endpoint from a Firefox startup line. Firefox prints the
/// server address; a direct connection opens its session at `/session`.
fn extract_bidi_url(line: &str) -> Option<String> {
    let url = line[line.find("ws://")?..].split_whitespace().next()?;
    Some(if url.ends_with("/session") { url.into() } else { format!("{}/session", url.trim_end_matches('/')) })
}

/// Reserve a loopback port for Firefox's own debugging server.
async fn reserve_loopback_port() -> Result<u16> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .context("reserve a loopback port for the firefox debugging server")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn engine_preference_names_a_family_or_a_program_and_a_directory_installation_is_found() {
        use std::os::unix::fs::PermissionsExt;

        let choose = EngineChoice::from_preferences;
        assert_eq!(choose(Some("auto"), None), EngineChoice::Any);
        assert_eq!(choose(Some("auto"), Some("firefox")), EngineChoice::Family(EngineFamily::Firefox));
        assert_eq!(choose(Some("chromium"), Some("/opt/b")), EngineChoice::Family(EngineFamily::Chromium));
        assert_eq!(choose(None, Some("/opt/b")), EngineChoice::Program("/opt/b".into()));

        let root = std::env::temp_dir().join(format!("shenko-engine-{}", std::process::id()));
        let program = root.join("chrome-linux/chrome");
        std::fs::create_dir_all(program.parent().unwrap()).unwrap();
        std::fs::write(&program, "#!/bin/sh\necho Chromium 1.2.3\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let named = |path: &Path| EngineChoice::Program(path.to_string_lossy().into_owned());
        for path in [root.as_path(), program.as_path()] {
            let engines = discover(&named(path), &[]).await.unwrap().engines;
            assert_eq!((engines[0].path.as_path(), engines[0].version.as_str()), (program.as_path(), "Chromium 1.2.3"));
        }
        assert!(discover(&named(&root.join("missing")), &[]).await.is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_plugin_engine_comes_before_installed_ones_and_a_broken_one_is_named() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("shenko-plugin-engine-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let program = root.join("camoucat-bin");
        std::fs::write(&program, "#!/bin/sh\necho \"Camoucat $BUILD\"\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let broken = root.join("broken-bin");
        std::fs::write(&broken, "#!/bin/sh\necho libgtk-3.so.0 is missing >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).unwrap();
        let announce = |name: &str, program: &Path| {
            let file = root.join(name);
            let engine = serde_json::json!({
                "schema": ENGINE_FILE_SCHEMA, "family": "firefox", "program": program, "version": "159.0", "env": {"BUILD": "159.0"},
            });
            std::fs::write(&file, engine.to_string()).unwrap();
            file
        };
        let files = [
            root.join("not-written-yet.json"),
            announce("broken.json", &broken),
            announce("ready.json", &program),
        ];
        for choice in [EngineChoice::Any, EngineChoice::Family(EngineFamily::Firefox), EngineChoice::Program("camoucat".into())] {
            let found = discover(&choice, &files).await.unwrap();
            let first = &found.engines[0];
            assert_eq!((first.path.as_path(), first.version.as_str()), (program.as_path(), "Camoucat 159.0"), "{choice:?}");
            assert!(found.notes[0].contains("not ready yet") && found.notes[1].contains("does not start"), "{:?}", found.notes);
        }
        let chromium = discover(&EngineChoice::Family(EngineFamily::Chromium), &files).await.unwrap();
        assert!(chromium.engines.iter().all(|engine| engine.path != program));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
