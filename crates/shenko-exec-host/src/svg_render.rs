//! Pure-Rust bounded SVG → PNG rasterizer and pluggable `svg.render` (`svg2png`) tool.
//!
//! Uses `resvg` + `tiny-skia` with zero external binary or C dependencies so it
//! works everywhere (including Linux servers and Android). External resource
//! references (`file://`, relative hrefs, remote URLs) inside SVGs are
//! explicitly disabled (K6), and input bytes, output dimensions, total pixels,
//! and output bytes are strictly bounded to prevent OOM.

use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use resvg::usvg::fontdb::{Database, Family};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_kernel::task::{
    NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation, ShellCommand,
};
use shenko_store::Store;
use shenko_types::{
    effect::{
        CancelContract, CheckpointContract, EffectActionKind, EffectContract,
        EffectContractBuilder, ExternalEffect, GuaranteeBasis, IdempotencyGuarantee,
        LifecycleContract, ResourceAccess,
    },
    ids::EntityId,
    operation::{
        AttemptDispatchStage, EffectStatus, OperationOutcome, OperationRecord, OperationState,
        ResourceBindings,
    },
    plugin_runtime::NativeCapabilityDeclaration,
    task::{ImplementationRef, TaskRecord},
};
use std::{
    path::{Component, Path, PathBuf},
    sync::{Arc, LazyLock, OnceLock},
};

use crate::research_task::{operation_parts, record_outcome, seal};

pub const SVG_RENDER_KIND: &str = "svg.render";
const OPERATION: &str = "svg.render.v1";
const CONTRACT: &[u8] = b"shenko.svg.render/v1: rasterize bounded SVG markup from /home, CAS, or \
    inline input into a PNG sealed in CAS and optionally written under /home; external SVG hrefs \
    are disabled and dimensions/bytes are strictly bounded";

/// Maximum accepted SVG source size (4 MiB).
pub const MAX_SVG_INPUT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum rendered width or height in pixels.
pub const MAX_RENDER_DIM: u32 = 4096;
/// Maximum rendered pixel count (4096 x 4096 = 16,777,216 pixels, 64 MiB RGBA).
pub const MAX_RENDER_PIXELS: u64 = 4096 * 4096;
/// Maximum encoded PNG size (20 MiB).
pub const MAX_PNG_OUTPUT_BYTES: usize = 20 * 1024 * 1024;
const MIN_SCALE: f32 = 0.05;
const MAX_SCALE: f32 = 8.0;

static SYSTEM_FONTS: LazyLock<Arc<Database>> = LazyLock::new(|| {
    let mut db = Database::new();
    db.load_system_fonts();
    // 系统字体优先。最后复用仓库内的 OFL 子集，覆盖无系统字体时的英文和常用汉字。
    db.load_font_data(include_bytes!("../../shenko-compact-snap/fonts/SnapMono.otf").to_vec());

    // fontdb 的通用族可能指向未安装的字体。usvg 在所有候选之后还会尝试 serif。
    let available = |name: &&str| {
        db.faces()
            .any(|f| f.families.iter().any(|(n, _)| n == *name))
    };
    let sans = [
        db.family_name(&Family::SansSerif),
        "DejaVu Sans",
        "Liberation Sans",
        "Noto Sans",
        "Roboto",
    ]
    .into_iter()
    .find(available)
    .unwrap_or("Snap Mono");
    let serif = [
        db.family_name(&Family::Serif),
        "DejaVu Serif",
        "Liberation Serif",
        "Noto Serif",
    ]
    .into_iter()
    .find(available)
    .unwrap_or(sans);
    let (sans, serif) = (sans.to_owned(), serif.to_owned());
    db.set_sans_serif_family(sans);
    db.set_serif_family(serif);
    Arc::new(db)
});

/// Options controlling SVG rasterization dimensions and background.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SvgRenderOptions {
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub scale: Option<f32>,
    #[serde(default)]
    pub background: Option<String>,
}

/// A bounded, successfully rasterized PNG image.
#[derive(Debug, Clone)]
pub struct RenderedPng {
    pub png_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Sniff whether raw bytes appear to be an SVG document (after optional UTF-8
/// BOM, XML declaration, comments, and DOCTYPE preamble).
pub fn looks_like_svg(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > MAX_SVG_INPUT_BYTES {
        return false;
    }
    let head = &bytes[..bytes.len().min(4096)];
    let text = match std::str::from_utf8(head) {
        Ok(text) => text,
        Err(err) if err.error_len().is_none() => {
            std::str::from_utf8(&head[..err.valid_up_to()]).unwrap_or("")
        }
        Err(_) => return false,
    };
    has_svg_root_tag(text)
}

fn has_svg_root_tag(text: &str) -> bool {
    let mut rest = text.trim_start_matches('\u{feff}').trim_start();
    loop {
        if rest.starts_with("<?") {
            let Some(end) = rest.find("?>") else {
                return false;
            };
            rest = rest[end + 2..].trim_start();
        } else if rest.starts_with("<!--") {
            let Some(end) = rest.find("-->") else {
                return false;
            };
            rest = rest[end + 3..].trim_start();
        } else if rest
            .as_bytes()
            .get(..9)
            .is_some_and(|head| head.eq_ignore_ascii_case(b"<!doctype"))
        {
            let Some(end) = rest.find('>') else {
                return false;
            };
            rest = rest[end + 1..].trim_start();
        } else {
            break;
        }
    }
    if !rest
        .as_bytes()
        .get(..4)
        .is_some_and(|head| head.eq_ignore_ascii_case(b"<svg"))
    {
        return false;
    }
    // Matched 4 ASCII bytes ("<svg"), so index 4 is always a char boundary.
    let after = &rest[4..];
    after
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_whitespace() || matches!(ch, '>' | '/'))
}

fn parse_background(spec: &str) -> Result<Option<resvg::tiny_skia::Color>, String> {
    let s = spec.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("transparent") || s.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    if s.eq_ignore_ascii_case("white") {
        return Ok(Some(resvg::tiny_skia::Color::WHITE));
    }
    if s.eq_ignore_ascii_case("black") {
        return Ok(Some(resvg::tiny_skia::Color::BLACK));
    }
    let hex = s
        .strip_prefix('#')
        .ok_or_else(|| format!("unsupported background color {spec:?}; use #rrggbb, #rrggbbaa, white, black, or transparent"))?;
    if !hex.is_ascii() {
        return Err(format!("invalid hex background color {spec:?}"));
    }
    let (r, g, b, a) = match hex.len() {
        3 | 4 => {
            let digits: Vec<u8> = hex
                .chars()
                .map(|c| c.to_digit(16).map(|d| (d as u8) * 17))
                .collect::<Option<_>>()
                .ok_or_else(|| format!("invalid hex background color {spec:?}"))?;
            (digits[0], digits[1], digits[2], *digits.get(3).unwrap_or(&255))
        }
        6 | 8 => {
            let parse_pair = |i: usize| {
                u8::from_str_radix(&hex[i..i + 2], 16)
                    .map_err(|_| format!("invalid hex background color {spec:?}"))
            };
            let a = if hex.len() == 8 { parse_pair(6)? } else { 255 };
            (parse_pair(0)?, parse_pair(2)?, parse_pair(4)?, a)
        }
        _ => return Err(format!("invalid hex background color {spec:?}")),
    };
    Ok(Some(resvg::tiny_skia::Color::from_rgba8(r, g, b, a)))
}

/// Rasterize SVG bytes into a bounded PNG buffer using pure-Rust `resvg` + `tiny-skia`.
pub fn render_svg_to_png(svg_bytes: &[u8], options: &SvgRenderOptions) -> Result<RenderedPng, String> {
    if svg_bytes.is_empty() {
        return Err("SVG input is empty".into());
    }
    if svg_bytes.len() > MAX_SVG_INPUT_BYTES {
        return Err(format!(
            "SVG input is {} bytes; maximum allowed is {} bytes",
            svg_bytes.len(),
            MAX_SVG_INPUT_BYTES
        ));
    }
    if let Some(scale) = options.scale
        && (!scale.is_finite() || !(MIN_SCALE..=MAX_SCALE).contains(&scale))
    {
        return Err(format!("scale must be finite and within {MIN_SCALE}..={MAX_SCALE}"));
    }
    if let Some(w) = options.width
        && (w == 0 || w > MAX_RENDER_DIM)
    {
        return Err(format!("width must be 1..={MAX_RENDER_DIM}"));
    }
    if let Some(h) = options.height
        && (h == 0 || h > MAX_RENDER_DIM)
    {
        return Err(format!("height must be 1..={MAX_RENDER_DIM}"));
    }
    let background = match options.background.as_deref() {
        Some(spec) => parse_background(spec)?,
        None => None,
    };

    let missing = OnceLock::new();
    let mut usvg_opt = resvg::usvg::Options {
        resources_dir: None,
        fontdb: Arc::clone(&SYSTEM_FONTS),
        ..Default::default()
    };
    // 在排版器放弃回退时记录首个缺字，即使字体没有可见的 .notdef 轮廓也能报错。
    let fallback = usvg_opt.font_resolver.select_fallback;
    let first_missing = &missing;
    usvg_opt.font_resolver.select_fallback = Box::new(move |ch, used, db| {
        let id = fallback(ch, used, db);
        if id.is_none() {
            first_missing.get_or_init(|| ch);
        }
        id
    });
    // K6: never resolve external file paths or URLs referenced inside an SVG.
    usvg_opt.image_href_resolver.resolve_string = Box::new(|_, _| None);

    let tree = resvg::usvg::Tree::from_data(svg_bytes, &usvg_opt)
        .map_err(|err| format!("invalid SVG markup: {err}"))?;
    if let Some(&ch) = missing.get() {
        return Err(format!(
            "SVG text has no available glyph for U+{:04X}; install a matching font or convert text to paths",
            ch as u32
        ));
    }
    let orig = tree.size();
    let (orig_w, orig_h) = (orig.width(), orig.height());
    if !orig_w.is_finite() || !orig_h.is_finite() || orig_w <= 0.0 || orig_h <= 0.0 {
        return Err("SVG has non-positive or non-finite dimensions".into());
    }

    let (target_w, target_h) = match (options.width, options.height, options.scale) {
        (Some(w), Some(h), _) => (w, h),
        (Some(w), None, _) => {
            let h = (orig_h * (w as f32 / orig_w)).round();
            if !h.is_finite() || h < 1.0 || h > MAX_RENDER_DIM as f32 {
                return Err(format!(
                    "computed SVG height {h} exceeds limit 1..={MAX_RENDER_DIM}"
                ));
            }
            (w, h as u32)
        }
        (None, Some(h), _) => {
            let w = (orig_w * (h as f32 / orig_h)).round();
            if !w.is_finite() || w < 1.0 || w > MAX_RENDER_DIM as f32 {
                return Err(format!(
                    "computed SVG width {w} exceeds limit 1..={MAX_RENDER_DIM}"
                ));
            }
            (w as u32, h)
        }
        (None, None, Some(scale)) => {
            let w = (orig_w * scale).ceil();
            let h = (orig_h * scale).ceil();
            if !w.is_finite() || !h.is_finite() || w < 1.0 || h < 1.0
                || w > MAX_RENDER_DIM as f32 || h > MAX_RENDER_DIM as f32
            {
                return Err(format!(
                    "scaled SVG dimensions {w}x{h} exceed limit 1..={MAX_RENDER_DIM}"
                ));
            }
            (w as u32, h as u32)
        }
        (None, None, None) => {
            let w = orig_w.ceil();
            let h = orig_h.ceil();
            if w > MAX_RENDER_DIM as f32 || h > MAX_RENDER_DIM as f32 {
                return Err(format!(
                    "SVG intrinsic dimensions {w}x{h} exceed limit {MAX_RENDER_DIM}x{MAX_RENDER_DIM}; pass explicit width/height within bounds"
                ));
            }
            ((w as u32).max(1), (h as u32).max(1))
        }
    };

    let pixels = u64::from(target_w).saturating_mul(u64::from(target_h));
    if pixels == 0 || pixels > MAX_RENDER_PIXELS {
        return Err(format!(
            "target pixel count {target_w}x{target_h} exceeds limit {MAX_RENDER_PIXELS}"
        ));
    }

    let mut pixmap = resvg::tiny_skia::Pixmap::new(target_w, target_h)
        .ok_or_else(|| format!("could not allocate {target_w}x{target_h} pixmap"))?;
    if let Some(color) = background {
        pixmap.fill(color);
    }
    let transform =
        resvg::tiny_skia::Transform::from_scale(target_w as f32 / orig_w, target_h as f32 / orig_h);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let png_bytes = pixmap
        .encode_png()
        .map_err(|err| format!("PNG encoding failed: {err}"))?;
    if png_bytes.len() > MAX_PNG_OUTPUT_BYTES {
        return Err(format!(
            "rendered PNG is {} bytes; maximum allowed is {} bytes",
            png_bytes.len(),
            MAX_PNG_OUTPUT_BYTES
        ));
    }
    Ok(RenderedPng {
        png_bytes,
        width: target_w,
        height: target_h,
    })
}

/// Safely read a regular file confined strictly under `<home>`.
fn read_home_file(home: &Path, guest: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    let relative = Path::new(guest.strip_prefix("/home/").ok_or("path must start with /home/")?);
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(format!("invalid /home path: {guest}"));
    }
    let root = home
        .canonicalize()
        .map_err(|err| format!("cannot open /home: {err}"))?;
    let path = root
        .join(relative)
        .canonicalize()
        .map_err(|err| format!("cannot read {guest}: {err}"))?;
    if !path.starts_with(&root) {
        return Err(format!("path escapes /home: {guest}"));
    }
    let meta = std::fs::metadata(&path).map_err(|err| format!("cannot stat {guest}: {err}"))?;
    if !meta.is_file() {
        return Err(format!("{guest} is not a regular file"));
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!(
            "{guest} is {} bytes; maximum allowed is {max_bytes} bytes",
            meta.len()
        ));
    }
    std::fs::read(&path).map_err(|err| format!("cannot read {guest}: {err}"))
}

/// Safely write a regular file confined strictly under `<home>`, refusing
/// symlinks and path traversal.
fn write_home_file(home: &Path, guest: &str, bytes: &[u8]) -> Result<(), String> {
    let relative = Path::new(guest.strip_prefix("/home/").ok_or("output path must start with /home/")?);
    let components: Vec<_> = relative.components().collect();
    if components.is_empty()
        || !components
            .iter()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(format!("invalid /home output path: {guest}"));
    }
    std::fs::create_dir_all(home).map_err(|err| format!("cannot prepare /home: {err}"))?;
    let root = home
        .canonicalize()
        .map_err(|err| format!("cannot open /home: {err}"))?;
    // Walk and verify every parent directory component without following symlinks.
    let mut current = root.clone();
    for part in &components[..components.len() - 1] {
        current.push(part);
        if let Ok(meta) = std::fs::symlink_metadata(&current) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!("output path {guest} traverses a non-directory or symlink"));
            }
        } else {
            std::fs::create_dir(&current)
                .map_err(|err| format!("cannot create parent directory for {guest}: {err}"))?;
        }
        let canon = current
            .canonicalize()
            .map_err(|err| format!("cannot resolve parent directory for {guest}: {err}"))?;
        if !canon.starts_with(&root) {
            return Err(format!("output path escapes /home: {guest}"));
        }
        current = canon;
    }
    let file_name = components
        .last()
        .ok_or_else(|| format!("invalid /home output path: {guest}"))?
        .as_os_str();
    let target = current.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&target)
        && (meta.file_type().is_symlink() || meta.is_dir())
    {
        return Err(format!("output path {guest} is a symlink or directory"));
    }
    let tmp = current.join(format!(".svg2png-{}.tmp", EntityId::new()));
    if let Err(err) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("failed to write {guest}: {err}"));
    }
    if let Err(err) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("failed to place {guest}: {err}"));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SvgRenderInput {
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    svg: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    scale: Option<f32>,
    #[serde(default)]
    background: Option<String>,
}

#[derive(Debug, Serialize)]
struct FrozenSvgRenderInput {
    input: Option<String>,
    output: Option<String>,
    inline_svg_bytes: Option<usize>,
    options: SvgRenderOptions,
}

/// Pluggable native task handler for `svg.render` (exposed in `bash` as `svg2png`).
pub struct SvgRenderHandler {
    store: Arc<Store>,
    home: PathBuf,
}

impl SvgRenderHandler {
    pub fn new(store: Arc<Store>, home: PathBuf) -> Self {
        Self { store, home }
    }

    fn plugin_id() -> EntityId {
        EntityId::derived("shenko.builtin-plugin", SVG_RENDER_KIND.as_bytes())
    }

    fn load_svg_bytes(&self, input: &SvgRenderInput) -> Result<Vec<u8>, String> {
        match (input.input.as_deref().map(str::trim).filter(|s| !s.is_empty()), input.svg.as_deref()) {
            (Some(_), Some(_)) => Err("provide either \"input\" or \"svg\", not both".into()),
            (None, None) => Err("provide \"input\" (/home/...svg, blake3:<64hex>, /objects/<64hex>) or inline \"svg\"".into()),
            (None, Some(svg)) => {
                if svg.len() > MAX_SVG_INPUT_BYTES {
                    return Err(format!("inline svg exceeds {MAX_SVG_INPUT_BYTES} bytes"));
                }
                Ok(svg.as_bytes().to_vec())
            }
            (Some(source), None) => {
                if source.starts_with("/home/") {
                    read_home_file(&self.home, source, MAX_SVG_INPUT_BYTES)
                } else if let Some(digest) = shenko_types::channel::parse_stored_object_digest(source) {
                    let len = self
                        .store
                        .cas
                        .object_len(&digest)
                        .map_err(|err| format!("CAS lookup failed: {err}"))?
                        .ok_or_else(|| format!("stored object {digest} does not exist"))?;
                    if len > MAX_SVG_INPUT_BYTES as u64 {
                        return Err(format!(
                            "stored object {digest} is {len} bytes; maximum SVG size is {MAX_SVG_INPUT_BYTES} bytes"
                        ));
                    }
                    self.store
                        .cas
                        .read_object(&digest)
                        .map_err(|err| format!("CAS read failed for {digest}: {err}"))
                } else {
                    Err(format!(
                        "unsupported input {source:?}; use /home/..., blake3:<64hex>, or /objects/<64hex>"
                    ))
                }
            }
        }
    }

    async fn run(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        let parsed = serde_json::from_value::<SvgRenderInput>(invocation.input.clone());
        let sealed_input = match &parsed {
            Ok(input) => seal(
                &self.store,
                &FrozenSvgRenderInput {
                    input: input.input.clone(),
                    output: input.output.clone(),
                    inline_svg_bytes: input.svg.as_ref().map(String::len),
                    options: SvgRenderOptions {
                        width: input.width,
                        height: input.height,
                        scale: input.scale,
                        background: input.background.clone(),
                    },
                },
                "svg-render-frozen-input",
            )?,
            Err(_) => seal(&self.store, &invocation.input, "svg-render-frozen-input")?,
        };
        let (mut operation, mut attempt) = operation_parts(
            &self.store,
            &invocation,
            CONTRACT,
            Self::plugin_id(),
            OPERATION,
            "svg.render",
            "svg-render-result-v1",
            "managed_workspace",
            sealed_input,
        )?;
        operation.effect_status = EffectStatus::Unknown;
        operation.resource_bindings_ref = seal(
            &self.store,
            &ResourceBindings {
                provider: OPERATION.into(),
                account_identity: String::new(),
                runtime_node: invocation.task_invocation.node_id.to_string(),
                mount_generation: 0,
                capability_level: "managed_workspace".into(),
                extra: json!({"home": self.home.display().to_string()}),
            },
            "svg-render-binding",
        )?;
        operation.acceptance_predicate_ref = seal(
            &self.store,
            &"bounded SVG was rasterized to PNG, sealed in CAS, and optionally written to /home",
            "svg-render-acceptance",
        )?;
        operation.retry_contract_ref = seal(
            &self.store,
            &"interrupted SVG rasterization is reconciled without silent replay",
            "svg-render-retry",
        )?;
        if let Some(existing) = self.store.arm_external_operation(
            &invocation.task_invocation,
            &mut operation,
            &mut attempt,
        )? {
            return Ok(existing);
        }

        let input = match parsed {
            Ok(input) => input,
            Err(error) => {
                return record_outcome(
                    &self.store,
                    &operation,
                    &attempt,
                    OPERATION,
                    &json!({"status": "error", "error": format!("invalid svg.render input: {error}")}),
                    OperationOutcome::Failed,
                    EffectStatus::None,
                );
            }
        };

        let svg_bytes = match self.load_svg_bytes(&input) {
            Ok(bytes) => bytes,
            Err(reason) => {
                return record_outcome(
                    &self.store,
                    &operation,
                    &attempt,
                    OPERATION,
                    &json!({"status": "error", "error": reason}),
                    OperationOutcome::Failed,
                    EffectStatus::None,
                );
            }
        };

        let options = SvgRenderOptions {
            width: input.width,
            height: input.height,
            scale: input.scale,
            background: input.background.clone(),
        };
        let rendered = tokio::task::spawn_blocking(move || render_svg_to_png(&svg_bytes, &options))
            .await
            .context("svg rasterization worker failed")?;

        let rendered = match rendered {
            Ok(rendered) => rendered,
            Err(reason) => {
                return record_outcome(
                    &self.store,
                    &operation,
                    &attempt,
                    OPERATION,
                    &json!({"status": "error", "error": reason}),
                    OperationOutcome::Failed,
                    EffectStatus::None,
                );
            }
        };

        let mut effect = EffectStatus::None;
        let output_path = input
            .output
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(out) = output_path {
            if let Err(reason) = write_home_file(&self.home, out, &rendered.png_bytes) {
                return record_outcome(
                    &self.store,
                    &operation,
                    &attempt,
                    OPERATION,
                    &json!({"status": "error", "error": reason}),
                    OperationOutcome::Failed,
                    EffectStatus::None,
                );
            }
            effect = EffectStatus::Complete;
        }

        let sealed = self
            .store
            .cas
            .seal_object(&rendered.png_bytes, "image/png", "svg-render", "bytes", 1)?;
        let mut body = json!({
            "status": "ok",
            "digest": sealed.object.digest,
            "object_path": format!("/objects/{}", sealed.object.digest.canonical_blake3_hex().unwrap_or_default()),
            "media_type": "image/png",
            "width": rendered.width,
            "height": rendered.height,
            "bytes": rendered.png_bytes.len(),
            "observation": {
                "images": [sealed.object],
            },
        });
        if let Some(out) = output_path {
            body["output"] = json!(out);
        }
        record_outcome(
            &self.store,
            &operation,
            &attempt,
            OPERATION,
            &body,
            OperationOutcome::Succeeded,
            effect,
        )
    }
}

#[async_trait]
impl NativeTaskHandler for SvgRenderHandler {
    fn joins_execution_on_cancel(&self) -> bool {
        false
    }

    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: SVG_RENDER_KIND.into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "native-svg-render/1".into(),
            authority_refs: vec!["wasm.managed_workspace.svg_render/v1".into()],
            prompt_section: Some(PROMPT.into()),
        })
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "input": {
                    "type": "string",
                    "description": "SVG source: /home/...svg, blake3:<64hex>, or /objects/<64hex>"
                },
                "output": {
                    "type": "string",
                    "description": "Optional PNG destination under /home/..."
                },
                "svg": {
                    "type": "string",
                    "description": "Inline SVG markup when not passing input"
                },
                "width": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_RENDER_DIM,
                    "description": "Target width in pixels (1..=4096)"
                },
                "height": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_RENDER_DIM,
                    "description": "Target height in pixels (1..=4096)"
                },
                "scale": {
                    "type": "number",
                    "minimum": 0.05,
                    "maximum": 8.0,
                    "description": "Scale factor (0.05..=8.0) when width/height omitted"
                },
                "background": {
                    "type": "string",
                    "description": "Optional background color (#rrggbb, #rrggbbaa, white, black, transparent)"
                }
            },
            "additionalProperties": false
        })
    }

    fn shell_command(&self) -> Option<ShellCommand> {
        Some(ShellCommand {
            name: "svg2png".into(),
            positional: vec!["input".into(), "output".into()],
        })
    }

    fn subject_calls_directly(&self) -> bool {
        true
    }

    fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
        let descriptor = self.descriptor()?;
        Ok(vec![
            EffectContractBuilder::new(
                descriptor.implementation_ref.plugin_id,
                descriptor.implementation(),
                OPERATION,
                descriptor.definition_version,
            )
            .resource("managed_home_mounts", "/home", ResourceAccess::ReadWrite)
            .action(EffectActionKind::Cancel)
            .idempotency(IdempotencyGuarantee::BestEffort)
            .external_effect(ExternalEffect {
                kind: "svg_png_write".into(),
                description: "may write a rasterized PNG file under /home when output is set"
                    .into(),
                reversible: false,
                compensation_possible: false,
            })
            .cancel(CancelContract {
                can_cancel_before_start: true,
                can_cancel_in_flight: false,
                cancel_confirms_stopped: false,
                may_have_partial_effect: false,
            })
            .checkpoint(CheckpointContract {
                capturable: vec!["rendered PNG in CAS and /home output".into()],
                excluded: vec![],
                coordinated: false,
                consistency: "atomic rename for /home output; sealed CAS object".into(),
            })
            .lifecycle(LifecycleContract {
                on_upgrade: "an interrupted render is not replayed automatically; its receipt stays readable".into(),
                on_uninstall: "new svg.render calls are withdrawn; rendered files and CAS objects remain".into(),
                on_crash: "reconcile marks an interrupted render as interrupted without re-running".into(),
                receipt_readable_after_removal: true,
            })
            .basis(GuaranteeBasis::ClaimOnly)
            .build(),
        ])
    }

    fn capabilities(&self) -> Vec<NativeCapabilityDeclaration> {
        vec![NativeCapabilityDeclaration {
            capability_id: SVG_RENDER_KIND.into(),
            version: "1".into(),
            description: "Rasterize SVG (/home/*.svg, blake3:<64hex>, /objects/<64hex>, or inline svg) to PNG, sealing it in CAS and optionally saving to /home/*.png; available in bash as `svg2png <input> [output]`".into(),
            usage: Some("Call directly or run `svg2png /home/diagram.svg /home/diagram.png` in bash".into()),
        }]
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        self.run(invocation).await
    }

    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> Result<OperationRecord> {
        let operation = self.store.external_operation(operation_id)?;
        ensure!(
            operation.task_id == task.task_id && operation.operation_name == OPERATION,
            "original_operation_contract_mismatch"
        );
        let attempt = self.store.external_operation_attempt(operation_id)?;
        if operation.state != OperationState::InFlight
            || attempt.dispatch_stage == AttemptDispatchStage::Ended
        {
            return Ok(operation);
        }
        record_outcome(
            &self.store,
            &operation,
            &attempt,
            OPERATION,
            &json!({"status": "error", "error": "the host stopped during svg.render; it was not re-run"}),
            OperationOutcome::Interrupted,
            EffectStatus::Unknown,
        )
    }
}

const PROMPT: &str = "svg.render/v1 renders SVG to PNG (in bash: `svg2png <input> [output] [--width N] \
[--height N] [--scale F] [--background #ffffff]`). Input JSON: {\"input\":\"/home/a.svg\" or \
\"blake3:<64hex>\" or \"/objects/<64hex>\", \"output\":\"/home/a.png\" (optional), \"svg\":\"<svg ...>\" \
(optional inline alternative to input), \"width\":1..4096, \"height\":1..4096, \"scale\":0.05..8, \
\"background\":\"#ffffff\" (optional)}. Seals the rendered PNG in CAS and returns its digest, \
dimensions, and image observation so you can inspect it before sending.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_rasterizer_renders_valid_svg_and_rejects_invalid_oversized_and_external_refs() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="96" height="64" viewBox="0 0 96 64">
            <rect width="96" height="64" fill="#223344"/>
            <circle cx="48" cy="32" r="20" fill="#ffaa00"/>
        </svg>"##;
        assert!(looks_like_svg(svg));
        assert!(looks_like_svg(b"<?xml version=\"1.0\"?><!-- c --><svg width=\"10\" height=\"10\"/>"));
        assert!(!looks_like_svg(b"\x89PNG\r\n\x1a\n"));
        assert!(!looks_like_svg("你好世界".as_bytes()));
        assert!(!looks_like_svg("a你好世界".as_bytes()));

        let rendered = render_svg_to_png(svg, &SvgRenderOptions::default()).unwrap();
        assert_eq!((rendered.width, rendered.height), (96, 64));
        assert!(rendered.png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        let scaled = render_svg_to_png(
            svg,
            &SvgRenderOptions {
                width: Some(192),
                background: Some("#ffffff".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!((scaled.width, scaled.height), (192, 128));

        // Invalid & oversized rejections (including multi-byte UTF-8 background values).
        assert!(render_svg_to_png(b"", &SvgRenderOptions::default()).is_err());
        assert!(render_svg_to_png(b"<not-svg>oops", &SvgRenderOptions::default()).is_err());
        for bad_bg in ["#红色", "红色", "#你好世界"] {
            assert!(
                render_svg_to_png(
                    svg,
                    &SvgRenderOptions {
                        background: Some(bad_bg.into()),
                        ..Default::default()
                    }
                )
                .is_err(),
                "{bad_bg}"
            );
        }
        let huge_dim = br#"<svg xmlns="http://www.w3.org/2000/svg" width="10000" height="10000"/>"#;
        assert!(render_svg_to_png(huge_dim, &SvgRenderOptions::default()).is_err());
        assert!(
            render_svg_to_png(
                svg,
                &SvgRenderOptions {
                    width: Some(MAX_RENDER_DIM + 1),
                    ..Default::default()
                }
            )
            .is_err()
        );
        let oversized_bytes = vec![b' '; MAX_SVG_INPUT_BYTES + 1];
        assert!(render_svg_to_png(&oversized_bytes, &SvgRenderOptions::default()).is_err());

        // External file href inside SVG is ignored (never reads host file).
        let with_href = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
            <image href="/etc/hostname" width="32" height="32"/>
            <rect width="32" height="32" fill="#00ff00"/>
        </svg>"##;
        let safe = render_svg_to_png(with_href, &SvgRenderOptions::default()).unwrap();
        assert_eq!((safe.width, safe.height), (32, 32));
    }

    #[test]
    fn svg_text_renders_english_and_distinct_chinese_glyphs() {
        for family in [
            "",
            r#"font-family="sans-serif""#,
            r#"font-family="DejaVu Sans""#,
        ] {
            // 固定各字的原点，让两个相同的缺字框在像素上完全重合。
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="256" height="96">
                    <g {family} font-size="32">
                        <text x="2" y="34">Hello, world!</text>
                        <text x="2 50 98" y="82">A中文</text>
                    </g>
                </svg>"#
            );
            let png = render_svg_to_png(svg.as_bytes(), &SvgRenderOptions::default()).unwrap();
            let image = resvg::tiny_skia::Pixmap::decode_png(&png.png_bytes).unwrap();
            let (english, mixed) = image.pixels().split_at(256 * 48);
            let (rows, _) = mixed.as_chunks::<256>();
            let [latin, zhong, wen] = [0, 48, 96].map(|x| {
                rows.iter()
                    .flat_map(|row| &row[x..x + 48])
                    .map(|p| p.alpha())
                    .collect::<Vec<_>>()
            });
            assert!(
                english.iter().filter(|p| p.alpha() > 0).count() > 500,
                "{family} 英文句子缺字"
            );
            for mask in [&latin, &zhong, &wen] {
                assert!(
                    mask.iter().filter(|&&a| a > 0).count() > 60,
                    "{family} 混排缺字"
                );
            }
            assert!(zhong != wen, "{family} 的中、文渲染成了相同的字形");
        }
    }

    #[test]
    fn svg_text_reports_an_unavailable_glyph() {
        let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"96\" height=\"48\">\
                   <text y=\"32\">A\u{10ffff}</text></svg>";
        let error = render_svg_to_png(svg.as_bytes(), &SvgRenderOptions::default()).unwrap_err();
        assert!(error.contains("U+10FFFF"), "{error}");
    }

    #[test]
    fn svg_home_io_enforces_confinement() {
        let dir = std::env::temp_dir().join(format!("shenko-svg-home-{}", EntityId::new()));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(dir.join("outside.svg"), "<svg width=\"8\" height=\"8\"/>").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("outside.svg"), home.join("link.svg")).unwrap();

        write_home_file(&home, "/home/sub/out.png", b"\x89PNG\r\n\x1a\n").unwrap();
        assert_eq!(read_home_file(&home, "/home/sub/out.png", 1024).unwrap(), b"\x89PNG\r\n\x1a\n");

        for bad in ["/home/../outside.svg", "/etc/passwd", "/home/"] {
            assert!(read_home_file(&home, bad, 1024).is_err(), "{bad}");
            assert!(write_home_file(&home, bad, b"x").is_err(), "{bad}");
        }
        #[cfg(unix)]
        {
            assert!(read_home_file(&home, "/home/link.svg", 1024).is_err());
            assert!(write_home_file(&home, "/home/link.svg", b"x").is_err());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
