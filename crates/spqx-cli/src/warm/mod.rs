//! Private local worker and explicit service lifecycle; dpty is an opt-in adapter.
#[cfg(unix)]
mod client;
#[cfg(unix)]
mod control;
#[cfg(unix)]
mod identity;
#[cfg(unix)]
mod server;
#[cfg(unix)]
mod state;
#[cfg(unix)]
mod supervisor;
#[cfg(all(test, unix))]
mod tests;
#[cfg(all(test, unix))]
mod tests_native;
#[cfg(unix)]
mod wire;

use crate::{
    config::Config,
    engine::{self, Reference, SynthStats},
    CommonOpts,
};
use anyhow::Result;
use clap::{Args, Subcommand};

#[derive(Debug, Args)]
pub struct ServiceArgs {
    #[command(subcommand)]
    command: ServiceCommand,
}
#[derive(Debug, Subcommand)]
enum ServiceCommand {
    /// Start the local controller without generating speech; idempotent.
    Start,
    /// Foreground controller; idle releases the model, not the process.
    Run {
        #[arg(long, hide = true)]
        managed_by_dpty: bool,
    },
    /// Cancel active synthesis and stop only this service.
    Stop,
    /// Inspect running state, prepared voice, memory and supervision.
    Status,
    /// Orderly stop/start (dpty mode submits an explicit restart request).
    Restart,
    /// Enable resume through the explicitly configured dpty recipe and request a start.
    Enable,
    /// Disable supervisor resume without stopping an active service.
    Disable,
}
impl ServiceArgs {
    pub fn run(self, common: &CommonOpts) -> Result<()> {
        #[cfg(unix)]
        {
            let config = common.load_config()?;
            let paths = state::Paths::configured()?;
            let value = match self.command {
                ServiceCommand::Run { managed_by_dpty } => {
                    unsafe {
                        libc::umask(0o077);
                    }
                    config.warm.validate()?;
                    if managed_by_dpty
                        && config.service.supervisor != crate::config::Supervisor::Dpty
                    {
                        anyhow::bail!("managed run requires service.supervisor=\"dpty\"");
                    }
                    let role = if managed_by_dpty {
                        "dpty"
                    } else {
                        "standalone"
                    };
                    return server::serve_policy(
                        &paths,
                        std::time::Duration::from_secs(config.warm.idle_seconds),
                        server::Native,
                        true,
                        role,
                    );
                }
                ServiceCommand::Start => {
                    client::start(&config)?;
                    status_value(&config, &paths)?
                }
                ServiceCommand::Stop => {
                    stop(&config, &paths)?;
                    serde_json::json!({"running":false,"stopped":true})
                }
                ServiceCommand::Restart => {
                    if config.service.supervisor == crate::config::Supervisor::Dpty {
                        supervisor::restart(&config, &paths)?;
                        serde_json::json!({"restart_requested":true,"supervisor":"dpty","placement":"unconfirmed"})
                    } else {
                        stop(&config, &paths)?;
                        client::start(&config)?;
                        status_value(&config, &paths)?
                    }
                }
                ServiceCommand::Enable => {
                    supervisor::set_enabled(&config, &paths, true)?;
                    serde_json::json!({"enabled":true,"supervisor":"dpty","start_requested":true,"placement":"unconfirmed"})
                }
                ServiceCommand::Disable => {
                    if config.service.supervisor == crate::config::Supervisor::Dpty {
                        supervisor::set_enabled(&config, &paths, false)?;
                    }
                    serde_json::json!({"enabled":false,"running_state_changed":false})
                }
                ServiceCommand::Status => status_value(&config, &paths)?,
            };
            if common.json {
                println!("{value}");
            } else {
                println!("{}", serde_json::to_string_pretty(&value)?);
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = (self, common);
            anyhow::bail!(
                "local service transport is not implemented on this platform; say remains cold"
            )
        }
    }
}
#[cfg(unix)]
fn stop(config: &Config, paths: &state::Paths) -> Result<()> {
    if config.service.supervisor == crate::config::Supervisor::Dpty {
        supervisor::stop(config, paths)?;
    } else if client::status(paths)?.is_some_and(|s| s.supervisor == "dpty") {
        anyhow::bail!(
            "service is dpty-managed; configure its recipe before stopping supervisor intent"
        );
    }
    client::stop(paths)?;
    Ok(())
}
#[cfg(unix)]
fn status_value(config: &Config, paths: &state::Paths) -> Result<serde_json::Value> {
    let enabled = supervisor::enabled(config)?;
    let Some(s) = client::status(paths)? else {
        return Ok(serde_json::json!({"running":false,"enabled":enabled,
            "start_requested_unconfirmed":supervisor::pending(config,paths)?}));
    };
    let memory = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &s.pid.to_string()])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|kb| kb * 1024);
    Ok(
        serde_json::json!({"running":true,"enabled":enabled,"pid":s.pid,"voice":s.voice,
        "prepared":s.prepared_key.is_some(),"model":s.model,"backend":s.backend,"busy":s.busy,
        "stopping":s.stopping,"rss_bytes":memory,"idle_seconds":s.idle_seconds,
        "persistent":s.persistent,"supervisor":s.supervisor}),
    )
}
pub(crate) fn worker(root: std::path::PathBuf, idle_seconds: u64, persistent: bool) -> Result<()> {
    #[cfg(unix)]
    {
        if !(1..=3600).contains(&idle_seconds) {
            anyhow::bail!("invalid warm idle timeout");
        }
        server::serve_policy(
            &state::Paths::new(root)?,
            std::time::Duration::from_secs(idle_seconds),
            server::Native,
            persistent,
            "standalone",
        )
    }
    #[cfg(not(unix))]
    {
        let _ = (root, idle_seconds, persistent);
        anyhow::bail!("warm transport unavailable")
    }
}
pub(crate) fn synthesize(
    config: &Config,
    reference: &Reference,
    text: &str,
    cold: bool,
    audio: impl FnMut(&[f32]) + Send,
) -> Result<SynthStats> {
    #[cfg(unix)]
    if config.warm.enabled && !cold {
        return client::synthesize(config, reference, text, audio);
    }
    let _ = cold;
    engine::synthesize_streaming(config, reference, text, audio)
}
