use crate::error::BuccaneerResult;
use clap::{Arg, ArgAction, Command};
use log::error;

mod commander_core;
mod commander_pro;
mod config;
mod cooler;
mod daemon;
mod error;
mod hydro_platinum;
mod ipc;
mod regulator;
mod telemetry;
mod tui;

const DEFAULT_CONFIG_PATH: &str = "buccaneer.toml";

fn main() -> BuccaneerResult<()> {
    let matches = Command::new("buccaneer")
        .version(env!("CARGO_PKG_VERSION"))
        .about(
            "Regulates fan speeds and monitors cooling devices via a client-server IPC architecture.",
        )
        .subcommand_required(false)
        .arg(
            Arg::new("socket")
                .long("socket")
                .help("Path to UNIX domain socket")
                .default_value(ipc::DEFAULT_SOCKET_PATH)
                .global(true),
        )
        .subcommand(
            Command::new("daemon")
                .about("Runs the backend hardware controller daemon")
                .arg(
                    Arg::new("config")
                        .short('c')
                        .long("config")
                        .help("Path to TOML config file")
                        .default_value(DEFAULT_CONFIG_PATH),
                )
                .arg(
                    Arg::new("target")
                        .short('t')
                        .long("target")
                        .help("Target temperature override (0 to 100 °C)")
                        .value_parser(clap::value_parser!(u8).range(0..=100)),
                )
                .arg(
                    Arg::new("delta")
                        .short('d')
                        .long("delta")
                        .help("Operational tick interval override in seconds (1 to 100)")
                        .value_parser(clap::value_parser!(u8).range(1..=100)),
                )
                .arg(
                    Arg::new("mock")
                        .short('m')
                        .long("mock")
                        .help("Run in mock device mode")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("debug")
                        .long("debug")
                        .help("Print detailed operational logs to stdout/stderr")
                        .action(ArgAction::SetTrue),
                ),
        )
        .subcommand(Command::new("ui").about("Runs the frontend TUI monitoring dashboard"))
        .get_matches();

    let debug_mode = matches
        .subcommand_matches("daemon")
        .is_some_and(|m| m.get_flag("debug"));
    let default_log_level = if debug_mode { "debug" } else { "info" };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(default_log_level))
        .init();

    let socket_path = matches
        .get_one::<String>("socket")
        .map(String::as_str)
        .unwrap_or(ipc::DEFAULT_SOCKET_PATH);

    if let Some(daemon_matches) = matches.subcommand_matches("daemon") {
        let config_path = daemon_matches
            .get_one::<String>("config")
            .map(String::as_str)
            .unwrap_or(DEFAULT_CONFIG_PATH);
        let mock_mode = daemon_matches.get_flag("mock");
        let cli_target = daemon_matches
            .get_one::<u8>("target")
            .map(|t| f32::from(*t));
        let cli_delta = daemon_matches.get_one::<u8>("delta").copied();

        let overrides = config::CliOverrides {
            target_temp: cli_target,
            delta_secs: cli_delta,
            mock_mode,
        };

        let (initial_config, reload_rx) =
            match config::ConfigManager::load_and_watch(config_path, overrides) {
                Ok(res) => res,
                Err(err) => {
                    error!("Failed to load config: {}", err);
                    return Err(err);
                }
            };

        daemon::ThermalDaemon::run(initial_config, reload_rx, socket_path, debug_mode)?;
        Ok(())
    } else {
        // Run frontend TUI dashboard by default or when "ui" subcommand is invoked
        tui::FrontendDashboard::run(socket_path)?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod test_util {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::SystemTime;

    static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    pub(crate) struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn create_temp_dir(prefix: &str) -> (TempDirGuard, PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("system clock after UNIX_EPOCH")
            .as_nanos();
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir_path = std::env::temp_dir().join(format!(
            "buccaneer_{}_test_{}_{}_{}",
            prefix,
            std::process::id(),
            nanos,
            seq
        ));
        fs::create_dir_all(&dir_path).expect("failed to create temp test directory");
        (TempDirGuard(dir_path.clone()), dir_path)
    }
}
