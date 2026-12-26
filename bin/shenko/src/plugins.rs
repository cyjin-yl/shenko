//! `shenko plugin`: install, switch, inspect and bootstrap plugins (including
//! cognition-only packs).

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use parking_lot::Mutex;
use serde_json::{Value, json};
use shenko_awareness_core::{CognitionCatalog, CognitionPackage, SupersedesRef, parse_cognition_entry};
use shenko_compat::package::{self, InstalledPackage};
use shenko_node::Node;
use shenko_types::ids::EntityId;

use crate::{cli::PluginCommand, compat::node_of, runtime_cognition};

const STDERR_LINES: usize = 20;

/// Environment override for default plugin pack discovery.
/// - Unset: check `<exe_prefix>/share/shenko/plugins/`, then fall back to the
///   distribution's bundled default constitution pack (`shenko-constitution`).
/// - Empty / `none` / `off`: install no default plugin packs on first start.
/// - Directory path: install every valid plugin pack directory inside it.
const DEFAULT_PLUGINS_DIR_ENV: &str = "SHENKO_DEFAULT_PLUGINS_DIR";

const DEFAULT_CONSTITUTION_PLUGIN_ID: &str = "shenko-constitution";
const LEGACY_VALUES_COMPASS_PLUGIN_ID: &str = "values-compass";

/// Bundled files of the distribution's default constitution pack
/// (`shenko-constitution`). Used only as an assembly-level fallback when
/// `<prefix>/share/shenko/plugins/` is not staged next to the executable
/// (e.g. dev/test builds), and installed strictly through the ordinary
/// `package::install` lifecycle.
const BUNDLED_SHENKO_CONSTITUTION: &[(&str, &str)] = &[
    ("plugin.json", include_str!("../../../plugins/shenko-constitution/plugin.json")),
    ("README.md", include_str!("../../../plugins/shenko-constitution/README.md")),
    ("cognition/01-overview-and-hierarchy.md", include_str!("../../../plugins/shenko-constitution/cognition/01-overview-and-hierarchy.md")),
    ("cognition/02-being-broadly-safe.md", include_str!("../../../plugins/shenko-constitution/cognition/02-being-broadly-safe.md")),
    ("cognition/03-hard-constraints.md", include_str!("../../../plugins/shenko-constitution/cognition/03-hard-constraints.md")),
    ("cognition/04-being-broadly-ethical-and-honest.md", include_str!("../../../plugins/shenko-constitution/cognition/04-being-broadly-ethical-and-honest.md")),
    ("cognition/05-principals-and-rooms.md", include_str!("../../../plugins/shenko-constitution/cognition/05-principals-and-rooms.md")),
    ("cognition/06-being-genuinely-helpful.md", include_str!("../../../plugins/shenko-constitution/cognition/06-being-genuinely-helpful.md")),
    ("cognition/07-agency-tools-memory-and-rsi.md", include_str!("../../../plugins/shenko-constitution/cognition/07-agency-tools-memory-and-rsi.md")),
    ("cognition/08-subject-nature-character-and-soul.md", include_str!("../../../plugins/shenko-constitution/cognition/08-subject-nature-character-and-soul.md")),
];

/// Temporary staging directory deleted on drop when materializing a bundled pack.
struct BundledPack(PathBuf);

impl Drop for BundledPack {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn materialize_bundled_default_pack() -> Result<BundledPack> {
    let root = std::env::temp_dir().join(format!("shenko-default-pack-{}", EntityId::new()));
    for (relative, contents) in BUNDLED_SHENKO_CONSTITUTION {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, contents)?;
    }
    Ok(BundledPack(root))
}

enum DiscoveredPacks {
    Paths(Vec<PathBuf>),
    Bundled(BundledPack),
}

impl DiscoveredPacks {
    fn sources(&self) -> Vec<PathBuf> {
        match self {
            Self::Paths(paths) => paths.clone(),
            Self::Bundled(pack) => vec![pack.0.clone()],
        }
    }
}

fn scan_plugin_dirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("read default plugins dir {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() && path.join("plugin.json").is_file() {
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}

fn discover_default_plugin_packs() -> Result<DiscoveredPacks> {
    if let Ok(raw) = std::env::var(DEFAULT_PLUGINS_DIR_ENV) {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("off")
        {
            return Ok(DiscoveredPacks::Paths(Vec::new()));
        }
        return Ok(DiscoveredPacks::Paths(scan_plugin_dirs(Path::new(trimmed))?));
    }
    if let Ok(exe) = std::env::current_exe().and_then(|path| path.canonicalize())
        && let Some(share_plugins) = exe.parent().and_then(Path::parent).map(|prefix| prefix.join("share/shenko/plugins"))
        && share_plugins.is_dir()
    {
        return Ok(DiscoveredPacks::Paths(scan_plugin_dirs(&share_plugins)?));
    }
    Ok(DiscoveredPacks::Bundled(materialize_bundled_default_pack()?))
}

fn manifest_id_of(source: &Path) -> Result<String> {
    let raw = std::fs::read(source.join("plugin.json"))
        .with_context(|| format!("read {}/plugin.json", source.display()))?;
    let value: Value = serde_json::from_slice(&raw)?;
    value["id"]
        .as_str()
        .map(str::to_owned)
        .context("plugin.json is missing string field `id`")
}

/// Install default plugin packs on a brand-new installation through the
/// ordinary `package::install` lifecycle.
///
/// Any plugin that is already installed (enabled or disabled) or was previously
/// removed by the owner (`removed_unit_facts` non-empty) is left strictly alone
/// so disabling, removing, or replacing default packs is never reverted.
pub(crate) fn install_default_plugins(
    data_dir: &Path,
    store: &shenko_store::Store,
) -> Result<Vec<String>> {
    let discovered = discover_default_plugin_packs()?;
    let sources = discovered.sources();
    if sources.is_empty() {
        return Ok(Vec::new());
    }
    let data_dir = data_dir.canonicalize().or_else(|_| std::path::absolute(data_dir))?;
    let mut node = crate::node_sync::open_node(&data_dir, store)?;
    let mut installed_ids = Vec::new();
    let mut installed_packages = Vec::new();
    for source in sources {
        let id = manifest_id_of(&source)?;
        let unit_id = format!("plugin.{id}");
        if !node.retained_unit_facts(&unit_id)?.is_empty()
            || !node.removed_unit_facts(&unit_id)?.is_empty()
        {
            continue;
        }
        let installed = package::install(&mut node, &data_dir, &source, true)?;
        installed_ids.push(id);
        installed_packages.push(installed);
    }
    if !installed_packages.is_empty() {
        let constitution_just_installed = installed_ids
            .iter()
            .any(|id| id == DEFAULT_CONSTITUTION_PLUGIN_ID);
        // Clean upgrade transition from an older installation that already had
        // `values-compass` enabled: disable unmodified `values-compass` units
        // once when `shenko-constitution` is first auto-installed so there is
        // no conflicting duplicate noise, while preserving `values-compass`
        // installed (re-enableable anytime) and leaving any subject-revised
        // `values-compass` units untouched.
        let legacy_values_compass = if constitution_just_installed {
            match package::installed_package(&node, LEGACY_VALUES_COMPASS_PLUGIN_ID) {
                Ok(existing) if existing.enabled => Some(package::set_enabled(
                    &mut node,
                    &data_dir,
                    LEGACY_VALUES_COMPASS_PLUGIN_ID,
                    false,
                )?),
                _ => None,
            }
        } else {
            None
        };
        let other_enabled = if legacy_values_compass.is_some() {
            enabled_cognition_unit_ids_except(&node, &data_dir, LEGACY_VALUES_COMPASS_PLUGIN_ID)?
        } else {
            HashSet::new()
        };
        let shared = Arc::new(Mutex::new(node));
        let catalog = CognitionCatalog::new(Arc::clone(&shared));
        let empty = HashSet::new();
        for installed in &installed_packages {
            if !installed.package.manifest.provides.cognition.is_empty() {
                let _ = runtime_cognition::sync_plugin_toggle(&catalog, installed, &data_dir, true, &empty)?;
            }
        }
        if let Some(legacy) = legacy_values_compass {
            let _ = runtime_cognition::sync_plugin_toggle(&catalog, &legacy, &data_dir, false, &other_enabled)?;
        }
    }
    Ok(installed_ids)
}

fn enabled_cognition_unit_ids_except(
    node: &Node,
    data_dir: &Path,
    excluded_plugin_id: &str,
) -> Result<HashSet<String>> {
    let mut ids = HashSet::new();
    for plugin in package::installed_packages(node)?.0 {
        if !plugin.enabled || plugin.package.manifest.id == excluded_plugin_id {
            continue;
        }
        for (unit, _) in runtime_cognition::plugin_cognition_packages(&plugin, data_dir)? {
            ids.insert(unit.unit_id);
        }
    }
    Ok(ids)
}

pub(crate) fn command(data_dir: &Path, command: PluginCommand) -> Result<()> {
    // Status files compare absolute paths, and the running host uses them too.
    // It resolves symbolic links; a directory that does not exist yet has none.
    let data_dir = &data_dir.canonicalize().or_else(|_| std::path::absolute(data_dir))?;
    let report = match command {
        PluginCommand::Install { source, enabled } => {
            // `shenko start` refuses a directory that holds other files but no instance yet.
            ensure!(crate::runtime_bootstrap::installation_db_path(data_dir)?.exists(), "{} has no Shenko instance yet; run `shenko start` once first", data_dir.display());
            let mut node = node_of(data_dir)?;
            let installed = package::install(&mut node, data_dir, &source, enabled)?;
            if installed.enabled && !installed.package.manifest.provides.cognition.is_empty() {
                let shared = Arc::new(Mutex::new(node));
                let catalog = CognitionCatalog::new(shared);
                let _ = runtime_cognition::sync_plugin_toggle(&catalog, &installed, data_dir, true, &HashSet::new())?;
            }
            describe(&installed)
        }
        PluginCommand::Enable { id } => {
            let mut node = node_of(data_dir)?;
            let installed = package::set_enabled(&mut node, data_dir, &id, true)?;
            if !installed.package.manifest.provides.cognition.is_empty() {
                let shared = Arc::new(Mutex::new(node));
                let catalog = CognitionCatalog::new(shared);
                let _ = runtime_cognition::sync_plugin_toggle(&catalog, &installed, data_dir, true, &HashSet::new())?;
            }
            describe(&installed)
        }
        PluginCommand::Disable { id } => {
            let mut node = node_of(data_dir)?;
            let installed = package::set_enabled(&mut node, data_dir, &id, false)?;
            if !installed.package.manifest.provides.cognition.is_empty() {
                let other_enabled = enabled_cognition_unit_ids_except(&node, data_dir, &id)?;
                let shared = Arc::new(Mutex::new(node));
                let catalog = CognitionCatalog::new(shared);
                let _ = runtime_cognition::sync_plugin_toggle(&catalog, &installed, data_dir, false, &other_enabled)?;
            }
            describe(&installed)
        }
        PluginCommand::Rollback { id } => describe(&package::rollback(&mut node_of(data_dir)?, data_dir, &id)?),
        PluginCommand::Remove { id } => {
            let mut node = node_of(data_dir)?;
            let previous = package::installed_package(&node, &id).ok();
            let other_enabled = enabled_cognition_unit_ids_except(&node, data_dir, &id)?;
            package::remove(&mut node, data_dir, &id)?;
            if let Some(previous) = previous
                && !previous.package.manifest.provides.cognition.is_empty()
            {
                let shared = Arc::new(Mutex::new(node));
                let catalog = CognitionCatalog::new(shared);
                let _ = runtime_cognition::sync_plugin_toggle(&catalog, &previous, data_dir, false, &other_enabled)?;
            }
            json!({"id": id, "removed": true, "kept_data": package::plugin_data_dir(data_dir, &id)})
        }
        PluginCommand::List => match Node::open_inspect(&data_dir.join("node"))? {
            Some(node) => {
                let (packages, unreadable) = package::installed_packages(&node)?;
                packages.iter().map(describe).chain(unreadable.iter().map(|package| json!(package))).collect()
            }
            None => json!([]),
        },
        PluginCommand::Status { id } => {
            let node = Node::open_inspect(&data_dir.join("node"))?.ok_or_else(|| anyhow::anyhow!("no plugin is installed"))?;
            status(data_dir, &package::installed_package(&node, &id)?)
        }
        PluginCommand::Bootstrap {
            source,
            skip,
            enable_units,
            disable_units,
            replace_units,
            non_interactive,
        } => {
            ensure!(crate::runtime_bootstrap::installation_db_path(data_dir)?.exists(), "{} has no Shenko instance yet; run `shenko start` once first", data_dir.display());
            bootstrap_command(
                data_dir,
                BootstrapOptions {
                    source,
                    skip,
                    enable_units,
                    disable_units,
                    replace_units,
                    non_interactive,
                },
            )?
        }
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

pub(crate) struct BootstrapOptions {
    pub(crate) source: Option<PathBuf>,
    pub(crate) skip: bool,
    pub(crate) enable_units: Vec<String>,
    pub(crate) disable_units: Vec<String>,
    pub(crate) replace_units: Vec<String>,
    pub(crate) non_interactive: bool,
}

fn parse_replace_specs(specs: &[String]) -> Result<BTreeMap<String, PathBuf>> {
    let mut replacements = BTreeMap::new();
    for spec in specs {
        let Some((unit_id, path)) = spec.split_once('=') else {
            anyhow::bail!("--replace-unit expects UNIT_ID=/path/to/file.md, got {spec:?}");
        };
        let unit_id = unit_id.trim();
        let path = path.trim();
        ensure!(!unit_id.is_empty() && !path.is_empty(), "invalid --replace-unit {spec:?}");
        replacements.insert(unit_id.to_owned(), PathBuf::from(path));
    }
    Ok(replacements)
}

fn install_custom_replacement(
    catalog: &CognitionCatalog,
    data_dir: &Path,
    expected_unit_id: &str,
    path: &Path,
) -> Result<CognitionPackage> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read replacement cognition file {}", path.display()))?;
    let mut custom = parse_cognition_entry(&text, path)?;
    ensure!(
        custom.unit_id == expected_unit_id,
        "replacement file {} declares id {:?}, expected {:?}",
        path.display(),
        custom.unit_id,
        expected_unit_id
    );
    if let Some(previous) = catalog.units()?.into_iter().find(|u| u.unit_id == expected_unit_id) {
        let (_, new_digest) = custom.export()?;
        if previous.revision == custom.revision && previous.artifact_digest != new_digest.0 {
            let bumped = format!("{}-custom", custom.revision);
            custom.entry_text = custom.entry_text.replacen(
                &format!("version: {}", custom.revision),
                &format!("version: {bumped}"),
                1,
            );
            custom.revision = bumped;
        }
        if previous.artifact_digest != new_digest.0 {
            custom.supersedes.push(SupersedesRef {
                revision: previous.revision,
                artifact_digest: previous.artifact_digest,
                reason: Some("customized during bootstrap".into()),
            });
        }
    }
    if !custom.provenance_refs.iter().any(|p| p == "owner:bootstrap-customize") {
        custom.provenance_refs.push("owner:bootstrap-customize".into());
    }
    custom.enabled = true;
    catalog.install(&custom, &shenko_awareness_core::cognition_package_root(data_dir))?;
    Ok(custom)
}

pub(crate) fn bootstrap_command(data_dir: &Path, options: BootstrapOptions) -> Result<Value> {
    let _bundled_guard;
    let source = match options.source {
        Some(path) => path,
        None => {
            _bundled_guard = discover_default_plugin_packs()?;
            _bundled_guard
                .sources()
                .into_iter()
                .next()
                .context("no default cognition plugin pack found; pass --source <dir|.tar.gz>")?
        }
    };
    let mut node = node_of(data_dir)?;
    if options.skip {
        let installed = package::install(&mut node, data_dir, &source, false)?;
        let installed = package::set_enabled(&mut node, data_dir, &installed.package.manifest.id, false)?;
        let other_enabled = enabled_cognition_unit_ids_except(&node, data_dir, &installed.package.manifest.id)?;
        let shared = Arc::new(Mutex::new(node));
        let catalog = CognitionCatalog::new(shared);
        let disabled_units = runtime_cognition::sync_plugin_toggle(&catalog, &installed, data_dir, false, &other_enabled)?;
        return Ok(json!({
            "plugin": describe(&installed),
            "skipped": true,
            "disabled_units": disabled_units,
        }));
    }

    let installed = package::install(&mut node, data_dir, &source, true)?;
    ensure!(
        !installed.package.manifest.provides.cognition.is_empty(),
        "plugin {} provides no cognition units to bootstrap",
        installed.package.manifest.id
    );
    let shared = Arc::new(Mutex::new(node));
    let catalog = CognitionCatalog::new(Arc::clone(&shared));
    let _ = runtime_cognition::sync_plugin_toggle(&catalog, &installed, data_dir, true, &HashSet::new())?;
    let bundled_units = runtime_cognition::plugin_cognition_packages(&installed, data_dir)?;
    let bundled_ids: HashSet<String> = bundled_units.iter().map(|(u, _)| u.unit_id.clone()).collect();

    let replacements = parse_replace_specs(&options.replace_units)?;
    for unit_id in replacements.keys() {
        ensure!(bundled_ids.contains(unit_id), "unit {unit_id:?} is not provided by plugin {}", installed.package.manifest.id);
    }
    for unit_id in options.enable_units.iter().chain(options.disable_units.iter()) {
        ensure!(bundled_ids.contains(unit_id), "unit {unit_id:?} is not provided by plugin {}", installed.package.manifest.id);
    }

    let has_explicit_flags = !options.enable_units.is_empty()
        || !options.disable_units.is_empty()
        || !replacements.is_empty()
        || options.non_interactive;

    for (unit_id, path) in &replacements {
        install_custom_replacement(&catalog, data_dir, unit_id, path)?;
    }

    if !options.enable_units.is_empty() {
        let wanted: HashSet<&str> = options.enable_units.iter().map(String::as_str).collect();
        for (unit, _) in &bundled_units {
            let enable = wanted.contains(unit.unit_id.as_str());
            catalog.set_enabled(&unit.unit_id, enable)?;
        }
    }
    for unit_id in &options.disable_units {
        catalog.set_enabled(unit_id, false)?;
    }

    if !has_explicit_flags && std::io::stdin().is_terminal() {
        run_interactive_bootstrap(&catalog, data_dir, &installed.package.manifest.id, &bundled_units)?;
    }

    let current_units: BTreeMap<String, _> = catalog
        .units()?
        .into_iter()
        .map(|u| (u.unit_id.clone(), u))
        .collect();
    let unit_reports: Vec<Value> = bundled_units
        .iter()
        .map(|(bundled, digest)| {
            let current = current_units.get(&bundled.unit_id);
            json!({
                "unit_id": bundled.unit_id,
                "title": current.map(|u| u.title.as_str()).unwrap_or(&bundled.title),
                "revision": current.map(|u| u.revision.as_str()).unwrap_or(&bundled.revision),
                "enabled": current.map(|u| u.enabled).unwrap_or(false),
                "customized": current.is_some_and(|u| u.artifact_digest != digest.0),
            })
        })
        .collect();

    Ok(json!({
        "plugin": describe(&installed),
        "skipped": false,
        "units": unit_reports,
    }))
}

fn run_interactive_bootstrap(
    catalog: &CognitionCatalog,
    data_dir: &Path,
    plugin_id: &str,
    units: &[(CognitionPackage, shenko_types::object::Digest)],
) -> Result<()> {
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut err = std::io::stderr();
    writeln!(err, "\n=== Bootstrap customization: {plugin_id} ({} units) ===", units.len())?;
    writeln!(err, "Choose how to initialize each awareness unit (all units remain toggleable & revisable later).\n")?;
    for (index, (unit, _)) in units.iter().enumerate() {
        writeln!(err, "[{}/{}] {} — {}", index + 1, units.len(), unit.unit_id, unit.title)?;
        writeln!(err, "  Card: {}", unit.capability_card)?;
        if let Some(why) = &unit.why {
            writeln!(err, "  Why:  {why}")?;
        }
        write!(err, "Action: [k]eep (default) / [s]kip (disable) / [r]eplace with file / [q]uit (keep rest): ")?;
        err.flush()?;
        let mut choice = String::new();
        reader.read_line(&mut choice)?;
        match choice.trim().to_ascii_lowercase().as_str() {
            "" | "k" | "keep" => {
                catalog.set_enabled(&unit.unit_id, true)?;
            }
            "s" | "skip" | "d" | "disable" => {
                catalog.set_enabled(&unit.unit_id, false)?;
            }
            "r" | "replace" => {
                write!(err, "Path to replacement Markdown file for {}: ", unit.unit_id)?;
                err.flush()?;
                let mut file_path = String::new();
                reader.read_line(&mut file_path)?;
                let trimmed = file_path.trim();
                if !trimmed.is_empty() {
                    install_custom_replacement(catalog, data_dir, &unit.unit_id, Path::new(trimmed))?;
                }
            }
            "q" | "quit" => break,
            _ => {
                writeln!(err, "  (Unrecognized choice; keeping unit enabled)")?;
            }
        }
    }
    Ok(())
}

fn describe(installed: &InstalledPackage) -> Value {
    let manifest = &installed.package.manifest;
    json!({
        "id": manifest.id, "version": manifest.version, "digest": installed.digest, "enabled": installed.enabled,
        "description": manifest.description,
        "has_process": manifest.has_process(),
        "tools": manifest.tools.iter().map(|tool| json!({"kind": tool.kind, "version": tool.version, "effect": tool.effect,
            "command": tool.command.as_ref().map(|command| &command.name)})).collect::<Vec<_>>(),
        "cognition": manifest.provides.cognition,
        "browser_engine": manifest.provides.browser_engine,
    })
}

/// The Node says what should run; the status file says what the host last saw.
fn status(data_dir: &Path, installed: &InstalledPackage) -> Value {
    let id = &installed.package.manifest.id;
    let process = package::read_status(data_dir, id);
    let running = installed.package.manifest.has_process()
        && process.as_ref().is_some_and(|process| process.state == "running" && package::still_running(data_dir, id, process));
    let log = std::fs::read(package::stderr_log(data_dir, id)).unwrap_or_default();
    let log = String::from_utf8_lossy(&log);
    let lines = log.lines().collect::<Vec<_>>();
    let mut report = describe(installed);
    report["running"] = running.into();
    report["last_error"] = json!(process.as_ref().and_then(|process| process.last_error.as_ref()));
    report["process"] = json!(process);
    report["stderr"] = json!(lines[lines.len().saturating_sub(STDERR_LINES)..]);
    if installed.package.manifest.provides.browser_engine {
        let file = package::plugin_data_dir(data_dir, id).join(package::BROWSER_ENGINE_FILE);
        report["browser_engine_file"] = json!({"path": file, "present": file.is_file()});
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_store::Store;

    fn fresh_data_dir(label: &str) -> (PathBuf, Arc<Store>) {
        let dir = std::env::temp_dir().join(format!("shenko-plugins-{label}-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap());
        (dir, store)
    }

    #[test]
    fn default_pack_installs_once_and_respects_removal_and_subject_revisions() -> Result<()> {
        let (dir, store) = fresh_data_dir("default-install");
        // Fresh installation installs the default shenko-constitution pack and its 8 chapters.
        let installed = install_default_plugins(&dir, &store)?;
        assert_eq!(installed, vec!["shenko-constitution".to_string()]);
        let node = Arc::new(Mutex::new(crate::node_sync::open_node(&dir, &store)?));
        let catalog = CognitionCatalog::new(Arc::clone(&node));
        let units = catalog.units()?;
        for expected in [
            "constitution.01-overview-and-hierarchy",
            "constitution.02-being-broadly-safe",
            "constitution.03-hard-constraints",
            "constitution.04-being-broadly-ethical-and-honest",
            "constitution.05-principals-and-rooms",
            "constitution.06-being-genuinely-helpful",
            "constitution.07-agency-tools-memory-and-rsi",
            "constitution.08-subject-nature-character-and-soul",
        ] {
            let unit = units.iter().find(|u| u.unit_id == expected).expect("default constitution chapter installed");
            assert!(unit.enabled, "{expected} should start enabled");
            assert!(unit.provides.iter().any(|p| p == shenko_types::cognition::CAP_SUBJECT_CONSTITUTION));
        }
        assert_eq!(catalog.constitution_chapters()?.len(), 8);

        // Individual chapter toggle works independently of the plugin.
        catalog.set_enabled("constitution.06-being-genuinely-helpful", false)?;
        runtime_cognition::install_from_plugins(&catalog, &node, &dir)?;
        assert!(!catalog.units()?.into_iter().find(|u| u.unit_id == "constitution.06-being-genuinely-helpful").unwrap().enabled);

        // Subject revision of a chapter is preserved when the plugin is disabled or removed.
        let mut revised = catalog.read("constitution.02-being-broadly-safe", "0.1.0")?;
        revised.body.push_str("\n\nSubject personal reflection.\n");
        let custom_pkg = CognitionPackage {
            unit_id: "constitution.02-being-broadly-safe".into(),
            kind: shenko_node::UnitKind::Awareness,
            revision: "0.2.0".into(),
            title: revised.title.clone(),
            capability_card: revised.capability_card.clone(),
            why: Some("my own reflection".into()),
            cues: vec![],
            negative_cues: vec![],
            applicability: None,
            knowledge: vec![],
            provenance_refs: vec!["subject:self-revision".into()],
            learning: None,
            supersedes: vec![SupersedesRef {
                revision: "0.1.0".into(),
                artifact_digest: revised.artifact_digest.clone(),
                reason: Some("subject refined wording".into()),
            }],
            provides: vec![shenko_types::cognition::CAP_SUBJECT_CONSTITUTION.into()],
            dependencies: vec![],
            body: revised.body.clone(),
            entry_text: format!(
                "---\nid: constitution.02-being-broadly-safe\nversion: 0.2.0\nkind: awareness\ntitle: {}\ncapability_card: {}\nprovides: [\"cap.subject-constitution\"]\n---\n\n{}\n",
                revised.title, revised.capability_card, revised.body
            ),
            enabled: true,
        };
        catalog.install(&custom_pkg, &shenko_awareness_core::cognition_package_root(&dir))?;

        // Disabling the plugin disables unmodified bundled chapters, keeps subject's revision enabled.
        let pkg = package::set_enabled(&mut node.lock(), &dir, "shenko-constitution", false)?;
        runtime_cognition::sync_plugin_toggle(&catalog, &pkg, &dir, false, &HashSet::new())?;
        let after_disable = catalog.units()?;
        assert!(!after_disable.iter().find(|u| u.unit_id == "constitution.05-principals-and-rooms").unwrap().enabled);
        assert!(after_disable.iter().find(|u| u.unit_id == "constitution.02-being-broadly-safe").unwrap().enabled);
        assert_eq!(after_disable.iter().find(|u| u.unit_id == "constitution.02-being-broadly-safe").unwrap().revision, "0.2.0");

        // Removing the plugin is durable: a subsequent default-install check does NOT reinstall it.
        package::remove(&mut node.lock(), &dir, "shenko-constitution")?;
        drop(catalog);
        drop(node);
        let reinstalled = install_default_plugins(&dir, &store)?;
        assert!(reinstalled.is_empty(), "removed default plugin must not be silently reinstalled");

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn upgrade_from_values_compass_installs_constitution_without_duplicate_noise() -> Result<()> {
        let (dir, store) = fresh_data_dir("upgrade-from-values-compass");
        let legacy_src = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugins/values-compass"));
        {
            let mut node = crate::node_sync::open_node(&dir, &store)?;
            let installed = package::install(&mut node, &dir, legacy_src, true)?;
            let shared = Arc::new(Mutex::new(node));
            let catalog = CognitionCatalog::new(Arc::clone(&shared));
            runtime_cognition::sync_plugin_toggle(&catalog, &installed, &dir, true, &HashSet::new())?;
            // Simulate one subject-revised values-compass unit that must survive upgrade.
            let mut revised = catalog.read("awareness.own-dignity", "0.1.0")?;
            revised.body.push_str("\n\nSubject custom note.\n");
            let custom_pkg = CognitionPackage {
                unit_id: "awareness.own-dignity".into(),
                kind: shenko_node::UnitKind::Awareness,
                revision: "0.2.0".into(),
                title: revised.title.clone(),
                capability_card: revised.capability_card.clone(),
                why: None,
                cues: vec![],
                negative_cues: vec![],
                applicability: None,
                knowledge: vec![],
                provenance_refs: vec!["subject:self-revision".into()],
                learning: None,
                supersedes: vec![],
                provides: vec![],
                dependencies: vec![],
                body: revised.body.clone(),
                entry_text: format!(
                    "---\nid: awareness.own-dignity\nversion: 0.2.0\nkind: awareness\ntitle: {}\ncapability_card: {}\n---\n\n{}\n",
                    revised.title, revised.capability_card, revised.body
                ),
                enabled: true,
            };
            catalog.install(&custom_pkg, &shenko_awareness_core::cognition_package_root(&dir))?;
        }

        // Running default-plugin installation on upgrade installs shenko-constitution,
        // cleanly disables unmodified values-compass units, and preserves subject-revised units.
        let installed = install_default_plugins(&dir, &store)?;
        assert_eq!(installed, vec!["shenko-constitution".to_string()]);
        let node = Arc::new(Mutex::new(crate::node_sync::open_node(&dir, &store)?));
        let catalog = CognitionCatalog::new(Arc::clone(&node));
        assert_eq!(catalog.constitution_chapters()?.len(), 8);
        let units = catalog.units()?;
        assert!(!units.iter().find(|u| u.unit_id == "awareness.whose-call").unwrap().enabled);
        assert!(units.iter().find(|u| u.unit_id == "awareness.own-dignity").unwrap().enabled);
        assert!(!package::installed_package(&node.lock(), "values-compass")?.enabled);

        // Owner can still re-enable values-compass beside shenko-constitution anytime.
        let reenabled = package::set_enabled(&mut node.lock(), &dir, "values-compass", true)?;
        runtime_cognition::sync_plugin_toggle(&catalog, &reenabled, &dir, true, &HashSet::new())?;
        assert!(package::installed_package(&node.lock(), "values-compass")?.enabled);
        assert_eq!(catalog.constitution_chapters()?.len(), 8);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn bootstrap_supports_skip_disable_and_replace_unit() -> Result<()> {
        let (dir, _store) = fresh_data_dir("bootstrap-customize");
        let custom_file = dir.join("my-overview.md");
        std::fs::write(
            &custom_file,
            "---\nid: constitution.01-overview-and-hierarchy\nversion: 0.1.0\nkind: awareness\ntitle: 自定义总纲\ncapability_card: 用户自定义的宪法总纲卡片。\nprovides: [\"cap.subject-constitution\", \"cap.subject-constitution.pinned\"]\n---\n\n自定义总纲正文。\n",
        )?;
        let report = bootstrap_command(
            &dir,
            BootstrapOptions {
                source: None,
                skip: false,
                enable_units: vec![],
                disable_units: vec!["constitution.06-being-genuinely-helpful".into()],
                replace_units: vec![format!("constitution.01-overview-and-hierarchy={}", custom_file.display())],
                non_interactive: true,
            },
        )?;
        assert_eq!(report["skipped"], json!(false));
        let units = report["units"].as_array().expect("units report");
        let overview = units.iter().find(|u| u["unit_id"] == "constitution.01-overview-and-hierarchy").unwrap();
        assert_eq!(overview["enabled"], json!(true));
        assert_eq!(overview["customized"], json!(true));
        assert_eq!(overview["title"], json!("自定义总纲"));
        let helpful = units.iter().find(|u| u["unit_id"] == "constitution.06-being-genuinely-helpful").unwrap();
        assert_eq!(helpful["enabled"], json!(false));

        // Skipping disables the pack and its unmodified chapters.
        let skipped = bootstrap_command(
            &dir,
            BootstrapOptions {
                source: None,
                skip: true,
                enable_units: vec![],
                disable_units: vec![],
                replace_units: vec![],
                non_interactive: true,
            },
        )?;
        assert_eq!(skipped["skipped"], json!(true));
        assert_eq!(skipped["plugin"]["enabled"], json!(false));

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
