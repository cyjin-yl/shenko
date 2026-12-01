//! Read-only channel diagnostics (`shenko channels doctor`).
use std::time::Duration;

use anyhow::Result;
use serde::Serialize;

use crate::cli::ChannelsCommand;

#[derive(Debug, Serialize)]
struct ChannelsDoctorOutput {
    read_only: bool,
    all_ok: bool,
    adapters: Vec<shenko_channel_adapters::ChannelDoctorReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    napcat: Option<shenko_channel_napcat::NapCatDoctorReport>,
}

pub(crate) async fn channels_command(command: ChannelsCommand) -> Result<()> {
    match command {
        ChannelsCommand::Doctor {
            config,
            napcat,
            napcat_account,
            napcat_access_token,
            timeout_secs,
            probe_ws,
        } => {
            anyhow::ensure!(
                config.is_some() || napcat.is_some(),
                "give at least one of --config <channels.json> or --napcat <ws_url>"
            );
            let timeout = Duration::from_secs(timeout_secs);
            let adapters = match config {
                Some(path) => {
                    let file = shenko_channel_adapters::AdapterConfigFile::load(&path)
                        .map_err(|error| anyhow::anyhow!(error))?;
                    let options = shenko_channel_adapters::DoctorOptions {
                        timeout,
                        probe_gateway_ws: probe_ws,
                    };
                    shenko_channel_adapters::diagnose_adapters(&file, options)
                        .await
                        .map_err(|error| anyhow::anyhow!(error))?
                }
                None => Vec::new(),
            };
            let napcat_report = match napcat {
                Some(ws_url) => Some(
                    shenko_channel_napcat::probe_napcat(
                        &ws_url,
                        napcat_access_token.as_deref(),
                        napcat_account,
                        timeout,
                    )
                    .await,
                ),
                None => None,
            };
            let all_ok = adapters.iter().all(|r| r.is_ok())
                && napcat_report.as_ref().is_none_or(|r| r.is_ok());
            let output = ChannelsDoctorOutput {
                read_only: true,
                all_ok,
                adapters,
                napcat: napcat_report,
            };
            println!("{}", serde_json::to_string_pretty(&output)?);
            anyhow::ensure!(
                output.all_ok,
                "channels doctor observed one or more non-ok probes; inspect the JSON report above"
            );
            Ok(())
        }
    }
}
