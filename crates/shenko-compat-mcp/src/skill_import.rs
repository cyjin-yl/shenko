//! Standard `SKILL.md` import into Shenko's toggleable, subject-revisable
//! cognition unit store (`CognitionCatalog` / `shenko-node`).
//!
//! Enforces strict path confinement under `<data_dir>/home` (no traversal,
//! no symlinks), strict size bounds, never modifies kernel prompts, and never
//! overwrites an existing unit silently unless `update: true` with a new
//! version is explicitly requested.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::Path;

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_awareness_core::{
    CognitionCatalog, MAX_CARD_BYTES, MAX_ENTRY_BYTES, cognition_package_root,
    parse_cognition_entry, reads_harness_capability,
};
use shenko_compat::dynamic_mcp::resolve_managed_home_path;
use shenko_node::UnitKind;
use shenko_types::object::Digest;

/// Maximum raw `SKILL.md` file size (leaves room for normalized Shenko
/// cognition frontmatter inside `MAX_ENTRY_BYTES = 64 KiB`).
pub const MAX_SKILL_FILE_BYTES: usize = 48 * 1024;
const MAX_NAME_CHARS: usize = 128;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillImportRequest {
    /// Path inside `/home/...` (directory containing `SKILL.md`, or direct `SKILL.md` file).
    pub path: String,
    /// Optional cognition unit id (defaults to `skill.<slug-from-name>`).
    #[serde(default)]
    pub unit_id: Option<String>,
    /// Optional revision string (defaults to frontmatter `version` or `"1.0.0"`).
    #[serde(default)]
    pub version: Option<String>,
    /// Whether the imported skill starts enabled (defaults to `true`).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Must be `true` to publish a new revision of an already-installed unit.
    #[serde(default)]
    pub update: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedStandardSkill {
    pub name: String,
    pub description: String,
    pub version: Option<String>,
    pub body: String,
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        return inner
            .replace("\\\"", "\"")
            .replace("\\n", "\n")
            .replace("\\t", "\t")
            .replace("\\\\", "\\");
    }
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return s[1..s.len() - 1].replace("''", "'");
    }
    s.to_owned()
}

/// Parse standard Agent Skills `SKILL.md` (YAML frontmatter `name` &
/// `description` + markdown body).
pub fn parse_standard_skill_md(content: &str) -> Result<ParsedStandardSkill> {
    let text = content.strip_prefix('\u{feff}').unwrap_or(content);
    ensure!(!text.is_empty(), "SKILL.md is empty");
    ensure!(text.len() <= MAX_SKILL_FILE_BYTES, "SKILL.md exceeds {MAX_SKILL_FILE_BYTES} bytes");

    let mut lines = text.split_inclusive('\n');
    let first = lines.next().context("SKILL.md is empty")?;
    ensure!(
        first.trim_end_matches(['\r', '\n']) == "---",
        "SKILL.md must begin with YAML frontmatter delimited by ---"
    );

    let mut frontmatter_lines = Vec::new();
    let mut consumed = first.len();
    let mut closed = false;
    for line in lines {
        consumed += line.len();
        if line.trim_end_matches(['\r', '\n']) == "---" {
            closed = true;
            break;
        }
        frontmatter_lines.push(line.trim_end_matches(['\r', '\n']));
    }
    ensure!(closed, "SKILL.md has unterminated YAML frontmatter");

    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut idx = 0usize;
    while idx < frontmatter_lines.len() {
        let line = frontmatter_lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            idx += 1;
            continue;
        }
        // Skip nested indented lines belonging to non-scalar YAML blocks (e.g. metadata:).
        if line.starts_with(' ') || line.starts_with('\t') {
            idx += 1;
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            idx += 1;
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let rest = rest.trim();
        if matches!(rest, "|" | "|-" | "|+" | ">" | ">-" | ">+") {
            let folded = rest.starts_with('>');
            idx += 1;
            let mut block = Vec::new();
            while idx < frontmatter_lines.len() {
                let sub = frontmatter_lines[idx];
                if sub.starts_with(' ') || sub.starts_with('\t') || sub.trim().is_empty() {
                    block.push(sub.trim());
                    idx += 1;
                } else {
                    break;
                }
            }
            let joined = if folded {
                block.join(" ")
            } else {
                block.join("\n")
            };
            fields.insert(key, joined.trim().to_owned());
        } else {
            fields.insert(key, unquote_yaml_scalar(rest));
            idx += 1;
        }
    }

    let name = fields
        .get("name")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .context("SKILL.md frontmatter requires a non-empty `name` field")?;
    ensure!(
        name.chars().count() <= MAX_NAME_CHARS && !name.chars().any(|c| c.is_control()),
        "SKILL.md `name` exceeds {MAX_NAME_CHARS} chars or contains control characters"
    );

    let description = fields
        .get("description")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .context("SKILL.md frontmatter requires a non-empty `description` field")?;
    ensure!(
        !description.chars().any(|c| c == '\0'),
        "SKILL.md `description` contains NUL byte"
    );

    let version = fields
        .get("version")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let body = text[consumed..].trim().to_owned();
    ensure!(!body.is_empty(), "SKILL.md must contain a non-empty markdown body");

    Ok(ParsedStandardSkill {
        name,
        description,
        version,
        body,
    })
}

fn slugify(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if matches!(ch, '-' | '_' | ' ' | '.' | '/') && !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() || !trimmed.starts_with(|c: char| c.is_ascii_lowercase()) {
        format!("s-{}", trimmed.trim_start_matches('-'))
    } else {
        trimmed
    }
}

fn validate_skill_unit_id(unit_id: &str) -> Result<()> {
    ensure!(
        unit_id.starts_with("skill.") && unit_id.len() > "skill.".len() && unit_id.len() <= 96,
        "imported skill unit_id {unit_id:?} must start with 'skill.' and be at most 96 bytes"
    );
    let suffix = &unit_id["skill.".len()..];
    ensure!(
        suffix.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && suffix
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.')),
        "invalid skill unit_id suffix in {unit_id:?}"
    );
    Ok(())
}

fn validate_version(version: &str) -> Result<()> {
    ensure!(
        !version.is_empty()
            && version.len() <= 64
            && version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+')),
        "invalid skill version {version:?}"
    );
    Ok(())
}

fn sanitize_frontmatter_line(raw: &str, max_bytes: usize) -> String {
    let collapsed = raw
        .chars()
        .map(|c| if c == '\r' || c == '\n' || c == '\t' { ' ' } else { c })
        .collect::<String>();
    let mut s = collapsed.trim().to_owned();
    while s.len() > max_bytes {
        s.truncate(s.floor_char_boundary(s.len().saturating_sub(1)));
    }
    s
}

/// Import a standard `SKILL.md` file or directory from `/home/...` into
/// `CognitionCatalog` as a toggleable, subject-revisable `UnitKind::Skill`.
pub fn import_standard_skill(
    data_dir: &Path,
    catalog: &CognitionCatalog,
    req: &SkillImportRequest,
) -> Result<Value> {
    let resolved = resolve_managed_home_path(data_dir, &req.path)?;
    let skill_file = if resolved.is_dir() {
        let candidate = resolved.join("SKILL.md");
        let meta = std::fs::symlink_metadata(&candidate).with_context(|| {
            format!("no SKILL.md found in directory {}", req.path)
        })?;
        ensure!(
            meta.file_type().is_file(),
            "SKILL.md must be a regular file, not a symlink or special file"
        );
        candidate
    } else {
        let meta = std::fs::symlink_metadata(&resolved)?;
        ensure!(
            meta.file_type().is_file(),
            "skill source must be a regular file, not a symlink or special file"
        );
        let fname = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        ensure!(
            fname == "SKILL.md" || fname.ends_with(".md"),
            "skill file must be SKILL.md or a .md file"
        );
        resolved
    };

    let file = std::fs::File::open(&skill_file)
        .with_context(|| format!("open {}", skill_file.display()))?;
    let mut raw_bytes = Vec::new();
    file.take(MAX_SKILL_FILE_BYTES as u64 + 1)
        .read_to_end(&mut raw_bytes)?;
    ensure!(
        raw_bytes.len() <= MAX_SKILL_FILE_BYTES,
        "SKILL.md exceeds size bound of {MAX_SKILL_FILE_BYTES} bytes"
    );
    let raw_text = std::str::from_utf8(&raw_bytes).context("SKILL.md is not valid UTF-8")?;
    let source_digest = Digest::blake3(&raw_bytes);
    let parsed = parse_standard_skill_md(raw_text)?;

    let unit_id = match &req.unit_id {
        Some(custom) => custom.trim().to_owned(),
        None => format!("skill.{}", slugify(&parsed.name)),
    };
    validate_skill_unit_id(&unit_id)?;

    let version = req
        .version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or(parsed.version.as_deref())
        .unwrap_or("1.0.0")
        .to_owned();
    validate_version(&version)?;

    // Never silently overwrite an existing cognition unit.
    let existing_versions = catalog.versions(&unit_id)?;
    let is_update = !existing_versions.is_empty();
    if is_update {
        let current_rev = existing_versions
            .iter()
            .find(|u| u.current)
            .or_else(|| existing_versions.last())
            .map(|u| u.revision.as_str())
            .unwrap_or("unknown");
        if !req.update {
            bail!(
                "skill unit {unit_id:?} already exists at revision {current_rev:?}; \
                 pass update=true with a new version to publish a new revision without overwriting"
            );
        }
        ensure!(
            existing_versions.iter().all(|u| u.revision != version),
            "skill unit {unit_id:?} already retains revision {version:?}; \
             provide a distinct version to preserve version history"
        );
    }

    let title = sanitize_frontmatter_line(&parsed.name, MAX_CARD_BYTES.min(128));
    let card = sanitize_frontmatter_line(&parsed.description, MAX_CARD_BYTES);
    let provides = vec![format!("skill:{unit_id}")];
    ensure!(
        !reads_harness_capability(&provides),
        "imported skill cannot declare kernel/harness prompt capabilities"
    );

    let entry_text = format!(
        "---\n\
         id: {unit_id}\n\
         version: {version}\n\
         kind: skill\n\
         title: {title}\n\
         capability_card: {card}\n\
         provides: [skill:{unit_id}]\n\
         provenance: [skill-import:{}, source-digest:{}]\n\
         enabled: {}\n\
         ---\n\n\
         {}\n",
        req.path.replace(['\r', '\n', ',', ']'], "_"),
        source_digest.0,
        if req.enabled { "true" } else { "false" },
        parsed.body,
    );
    ensure!(
        entry_text.len() <= MAX_ENTRY_BYTES,
        "rendered skill cognition unit exceeds {MAX_ENTRY_BYTES} bytes"
    );

    let package = parse_cognition_entry(&entry_text, Path::new("SKILL.md"))?;
    ensure!(package.kind == UnitKind::Skill, "imported unit must have kind=skill");
    ensure!(
        !reads_harness_capability(&package.provides),
        "imported skill cannot claim kernel/harness prompt capabilities"
    );

    let installed = catalog.install(&package, &cognition_package_root(data_dir))?;
    Ok(json!({
        "status": "ok",
        "unit_id": package.unit_id,
        "revision": package.revision,
        "artifact_digest": installed["artifact_digest"],
        "source_digest": source_digest,
        "title": package.title,
        "capability_card": package.capability_card,
        "enabled": package.enabled,
        "updated": is_update,
        "source_path": req.path,
        "modifies_kernel_prompt": false,
    }))
}

/// Toggle an installed Skill cognition unit on or off without altering its content.
pub fn toggle_skill(catalog: &CognitionCatalog, unit_id: &str, enabled: bool) -> Result<Value> {
    let units = catalog.units()?;
    let unit = units
        .into_iter()
        .find(|u| u.unit_id == unit_id)
        .with_context(|| format!("skill cognition unit {unit_id:?} is not installed"))?;
    ensure!(
        unit.kind == UnitKind::Skill,
        "unit {unit_id:?} is {:?}, not a Skill unit; use cognition tools for non-skill units",
        unit.kind
    );
    let outcome = catalog.set_enabled(unit_id, enabled)?;
    Ok(json!({
        "status": "ok",
        "unit_id": unit_id,
        "revision": unit.revision,
        "enabled": enabled,
        "outcome": outcome,
    }))
}
