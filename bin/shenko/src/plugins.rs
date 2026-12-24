//! `shenko plugin`: install, switch and inspect tool plugins.

use std::path::Path;

use anyhow::{Result, ensure};
use serde_json::{Value, json};
use shenko_compat::package::{self, InstalledPackage};
use shenko_node::Node;

use crate::{cli::PluginCommand, compat::node_of};

const STDERR_LINES: usize = 20;

pub(crate) fn command(data_dir: &Path, command: PluginCommand) -> Result<()> {
    // Status files compare absolute paths, and the running host uses them too.
    // It resolves symbolic links; a directory that does not exist yet has none.
    let data_dir = &data_dir.canonicalize().or_else(|_| std::path::absolute(data_dir))?;
    let report = match command {
        PluginCommand::Install { source, enabled } => {
            // `shenko start` refuses a directory that holds other files but no instance yet.
            ensure!(crate::runtime_bootstrap::installation_db_path(data_dir)?.exists(), "{} has no Shenko instance yet; run `shenko start` once first", data_dir.display());
            describe(&package::install(&mut node_of(data_dir)?, data_dir, &source, enabled)?)
        }
        PluginCommand::Enable { id } => describe(&package::set_enabled(&mut node_of(data_dir)?, data_dir, &id, true)?),
        PluginCommand::Disable { id } => describe(&package::set_enabled(&mut node_of(data_dir)?, data_dir, &id, false)?),
        PluginCommand::Rollback { id } => describe(&package::rollback(&mut node_of(data_dir)?, data_dir, &id)?),
        PluginCommand::Remove { id } => {
            package::remove(&mut node_of(data_dir)?, data_dir, &id)?;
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
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn describe(installed: &InstalledPackage) -> Value {
    let manifest = &installed.package.manifest;
    json!({
        "id": manifest.id, "version": manifest.version, "digest": installed.digest, "enabled": installed.enabled,
        "description": manifest.description,
        "tools": manifest.tools.iter().map(|tool| json!({"kind": tool.kind, "version": tool.version, "effect": tool.effect,
            "command": tool.command.as_ref().map(|command| &command.name)})).collect::<Vec<_>>(),
        "browser_engine": manifest.provides.browser_engine,
    })
}

/// The Node says what should run; the status file says what the host last saw.
fn status(data_dir: &Path, installed: &InstalledPackage) -> Value {
    let id = &installed.package.manifest.id;
    let process = package::read_status(data_dir, id);
    let running = process.as_ref().is_some_and(|process| process.state == "running" && package::still_running(data_dir, id, process));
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
