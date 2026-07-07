use crate::error::BuccaneerResult;
use clap::{Arg, Command};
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

fn main() -> BuccaneerResult<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let matches = Command::new("buccaneer")
        .version("1.0")
        .about("Regulates fan speeds and monitors cooling devices via a client-server IPC architecture.")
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
                        .default_value("buccaneer.toml"),
                )
                .arg(
                    Arg::new("target")
                        .short('t')
                        .long("target")
                        .help("Target temperature override (between 0 and 100)")
                        .value_parser(clap::value_parser!(u8).range(0..100)),
                )
                .arg(
                    Arg::new("delta")
                        .short('d')
                        .long("delta")
                        .help("Delta between operational ticks override")
                        .value_parser(clap::value_parser!(u8).range(0..100)),
                )
                .arg(
                    Arg::new("mock")
                        .short('m')
                        .long("mock")
                        .help("Run in mock device mode")
                        .action(clap::ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("debug")
                        .long("debug")
                        .help("Print detailed operational logs to stdout/stderr")
                        .action(clap::ArgAction::SetTrue),
                ),
        )
        .subcommand(
            Command::new("ui")
                .about("Runs the frontend TUI monitoring dashboard"),
        )
        .get_matches();

    let socket_path = matches.get_one::<String>("socket").unwrap();

    if let Some(daemon_matches) = matches.subcommand_matches("daemon") {
        let config_path = daemon_matches.get_one::<String>("config").unwrap();
        let mock_mode = *daemon_matches.get_one::<bool>("mock").unwrap();
        let debug_mode = *daemon_matches.get_one::<bool>("debug").unwrap();
        let cli_target = daemon_matches.get_one::<u8>("target").map(|t| *t as f32);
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
