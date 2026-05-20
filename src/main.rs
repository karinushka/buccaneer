use std::{
    collections::HashMap,
    io::Result,
    sync::mpsc::{self, Receiver, Sender},
    sync::{Arc, Mutex, RwLock},
    thread,
    time::{Duration, Instant},
};

use clap::{Arg, Command};
use commander_core::{CommanderCore, MockCommanderCoreDevice};
use commander_pro::{CommanderPro, MockCommanderDevice};

use cooler::{CoolingDevice, FanDuty};
use env_logger::Env;


use hydro_platinum::{HydroPlatinum, MockHydroDevice};
use log::{error, warn};
use notify::{EventKind, RecursiveMode, Watcher};
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode},
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    symbols::Marker,
    widgets::{Axis, Block, BorderType, Chart, Dataset, Paragraph, Sparkline},
};

mod commander_core;
mod commander_pro;
mod config;

mod cooler;
mod error;
mod hydro_platinum;

/// A PID (Proportional-Integral-Derivative) controller for temperature regulation.
#[derive(Debug)]
struct PIDController {
    pub target: f32,
    previous: f32,
    error_sum: f32,

    p_value: f32,
    d_value: f32,
    i_value: f32,
}

impl PIDController {
    /// Creates a new `PIDController` with a specified target temperature.
    pub fn new(target: f32) -> Self {
        Self {
            target,
            previous: target,
            error_sum: 0.0,

            p_value: 0.10,
            d_value: 0.05,
            i_value: 0.005,
        }
    }

    /// Calculates the control output based on the current input and PID parameters.
    pub fn control<T>(&mut self, input: T, passed: Duration) -> f32
    where
        T: Into<f32> + Copy + std::fmt::Debug,
    {
        let p = input.into() - self.target;
        let d = (input.into() - self.previous) / passed.as_secs_f32();

        self.previous = input.into();
        let result = self.p_value * p + self.d_value * d + self.i_value * self.error_sum;
        if result > 0.0 && result < 1.0 {
            self.error_sum += p;
        }
        result.clamp(0.0, 1.0)
    }
}

/// Manages a single cooling sensor and its associated PID controller on the backend.
struct Regulator {
    name: String,
    device_name: String,
    sensor_index: Option<u8>,
    controller: PIDController,
    temp_history: Vec<(f64, f64)>,
    fan_history: Vec<u64>,
    device: Arc<Mutex<dyn CoolingDevice>>,
    sensor_label: String,
    fan_labels: Vec<String>,
    last_sane_temp: Option<f32>,
}

impl Regulator {
    /// Creates a new `Regulator` instance.
    pub fn new(
        name: String,
        device_name: String,
        sensor_index: Option<u8>,
        target: f32,
        device: Arc<Mutex<dyn CoolingDevice>>,
        sensor_label: String,
        fan_labels: Vec<String>,
    ) -> Self {
        Self {
            name,
            device_name,
            sensor_index,
            controller: PIDController::new(target),
            temp_history: vec![],
            fan_history: vec![],
            device,
            sensor_label,
            fan_labels,
            last_sane_temp: None,
        }
    }

    /// Updates the regulator's state, calculates new fan duty, and records historical data.
    fn tick(&mut self, elapsed: Duration) {
        const MAX_SAMPLES: usize = 90;

        let last = self.temp_history.last().unwrap_or(&(0.0, 0.0)).0;

        let temp_reading = {
            let mut dev = self.device.lock().unwrap();
            match dev.read_snapshot() {
                Ok(snap) => {
                    let temp_opt = snap
                        .temperatures
                        .get(&self.sensor_label)
                        .or_else(|| {
                            if let Some(idx) = self.sensor_index {
                                snap.temperatures.get(&format!("{}", idx))
                            } else {
                                None
                            }
                        })
                        .or_else(|| snap.temperatures.values().next())
                        .copied();
                    temp_opt.ok_or_else(|| {
                        crate::error::BuccaneerError::Protocol(
                            "Sensor not found in snapshot".to_string(),
                        )
                    })
                }
                Err(e) => Err(e),
            }
        };

        let temp = match temp_reading {
            Ok(t) if t > 0.0 => {
                self.last_sane_temp = Some(t);
                t
            }
            Ok(t) => {
                if let Some(cached) = self.last_sane_temp {
                    warn!(
                        "Insane temperature reading ({:.2}°C). Using cached value: {:.2}°C",
                        t, cached
                    );
                    cached
                } else {
                    error!(
                        "Insane temperature reading ({:.2}°C) and no cached value available. Falling back to target: {:.2}°C",
                        t, self.controller.target
                    );
                    self.controller.target
                }
            }
            Err(err) => {
                if let Some(cached) = self.last_sane_temp {
                    warn!(
                        "Failed to read temperature ({}). Using cached value: {:.2}°C",
                        err, cached
                    );
                    cached
                } else {
                    error!(
                        "Failed to read temperature ({}) and no cached value available. Falling back to target: {:.2}°C",
                        err, self.controller.target
                    );
                    self.controller.target
                }
            }
        };

        // Always run the fans at 20% base speed.
        let fan_duty = ((0.2 + 0.8 * self.controller.control(temp, elapsed)) * 100.0) as u8;
        let last_fan_duty = *self.fan_history.last().unwrap_or(&20) as u8;
        if last_fan_duty != fan_duty {
            if let Ok(duty_val) = FanDuty::new(fan_duty) {
                let mut duties = HashMap::new();
                for label in &self.fan_labels {
                    duties.insert(label.clone(), duty_val);
                }
                if let Err(err) = self.device.lock().unwrap().apply_duties(&duties) {
                    error!("Failed to set fan duty: {}", err);
                }
            }
        }

        if self.temp_history.len() >= MAX_SAMPLES {
            self.temp_history.remove(0);
            self.fan_history.remove(0);
        }
        self.temp_history
            .push((last + 1000.0 * elapsed.as_secs_f64(), temp as f64));
        self.fan_history.push(fan_duty as u64);
    }
}


/// Snapshot state for a single regulator sent to the TUI.
#[derive(Clone, Debug)]
struct RegulatorState {
    pub name: String,
    pub device_name: String,
    pub target: f32,
    pub temp_history: Vec<(f64, f64)>,
    pub fan_history: Vec<u64>,
    pub status_text: String,
    pub all_temperatures: HashMap<String, f32>,
}

/// Full application snapshot state sent to the TUI.
#[derive(Clone, Debug)]
struct AppState {
    pub regulators: Vec<RegulatorState>,
}

/// Controls sent from TUI to the hardware controller backend.
enum BackendCommand {
    SetTarget { regulator_idx: usize, target: f32 },
    ReloadConfig(config::Config),
    Quit,
}

// --- Rendering Helpers (Frontend only) ---

fn render_regulator(frame: &mut Frame, area: Rect, state: &RegulatorState, focused: bool) {
    let border_color = if focused { Color::Blue } else { Color::White };
    let main_block = Block::bordered()
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(border_color));
    let inner = main_block.inner(area);
    frame.render_widget(main_block, area);

    let [top, bottom] =
        Layout::vertical(vec![Constraint::Percentage(80), Constraint::Percentage(20)]).areas(inner);
    let bottom_split: [Rect; 2] =
        Layout::horizontal(vec![Constraint::Fill(4), Constraint::Min(20)]).areas(bottom);

    render_temp_graph(frame, top, state);
    render_fan_speed(frame, bottom_split[0], state);
    render_status(frame, bottom_split[1], state);
}

fn render_status(frame: &mut Frame, rect: Rect, state: &RegulatorState) {
    let text_block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title("Status");
    let paragraph = Paragraph::new(state.status_text.clone())
        .left_aligned()
        .block(text_block);
    frame.render_widget(paragraph, rect);
}

fn render_fan_speed(frame: &mut Frame, rect: Rect, state: &RegulatorState) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title("Fan Speed");
    let sparkline = Sparkline::default()
        .block(block.title(format!("{}%", state.fan_history.last().unwrap_or(&0))))
        .data(&state.fan_history)
        .max(100)
        .style(Style::default().fg(Color::Yellow));
    frame.render_widget(sparkline, rect);
}

fn render_temp_graph(frame: &mut Frame, rect: Rect, state: &RegulatorState) {
    let target = state.target;
    let y_min = (target - 10.0).max(0.0) as f64;
    let y_max = (target + 10.0).min(100.0) as f64;
    let y_min_label = format!("{:.0}", y_min);
    let y_max_label = format!("{:.0}", y_max);

    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title_alignment(Alignment::Right)
        .title(format!(
            "Target temperature {:.02} °C (Device: {})",
            target, state.name
        ));
    let datasets = vec![
        Dataset::default()
            .marker(Marker::Dot)
            .style(Style::default().fg(Color::Cyan))
            .data(&state.temp_history),
    ];
    let chart = Chart::new(datasets)
        .block(block)
        .x_axis(
            Axis::default()
                .style(Style::default().fg(Color::Gray))
                .bounds([
                    state.temp_history.first().unwrap_or(&(0.0, 0.0)).0,
                    1.0 + state.temp_history.last().unwrap_or(&(0.0, 0.0)).0,
                ]),
        )
        .y_axis(
            Axis::default()
                .title(format!(
                    "{:.02} °C",
                    state.temp_history.last().unwrap_or(&(0.0, 0.0)).1
                ))
                .style(Style::default().fg(Color::Cyan))
                .labels([y_min_label.into(), y_max_label.bold()])
                .bounds([y_min, y_max]),
        );
    frame.render_widget(chart, rect);
}

// --- Prometheus HTTP Metrics Server (Exposition) ---

fn run_metrics_server(port: u16, shared_state: Arc<RwLock<Option<AppState>>>) {
    let server_addr = format!("0.0.0.0:{}", port);
    let server = match tiny_http::Server::http(&server_addr) {
        Ok(srv) => srv,
        Err(err) => {
            error!("Failed to start Prometheus HTTP metrics server on {}: {}", server_addr, err);
            return;
        }
    };
    log::info!("Prometheus metrics server listening on http://{}", server_addr);

    for request in server.incoming_requests() {
        if request.url() == "/metrics" {
            let state_lock = shared_state.read().unwrap();
            if let Some(ref state) = *state_lock {
                let body = format_prometheus_metrics(state);
                let response = tiny_http::Response::from_string(body)
                    .with_header(tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/plain; version=0.0.4"[..]).unwrap());
                let _ = request.respond(response);
            } else {
                let _ = request.respond(tiny_http::Response::from_string("No metrics cached yet").with_status_code(503));
            }
        } else {
            let _ = request.respond(tiny_http::Response::from_string("Not Found").with_status_code(404));
        }
    }
}

fn format_prometheus_metrics(state: &AppState) -> String {
    let mut out = String::new();
    let mut exported_temps = std::collections::HashSet::new();

    out.push_str("# HELP buccaneer_temperature_celsius Current temperature reading in Celsius\n");
    out.push_str("# TYPE buccaneer_temperature_celsius gauge\n");
    for reg in &state.regulators {
        for (sensor_label, &temp) in &reg.all_temperatures {
            let metric_key = format!("{}-{}", reg.device_name, sensor_label);
            if !exported_temps.contains(&metric_key) {
                exported_temps.insert(metric_key);
                out.push_str(&format!(
                    "buccaneer_temperature_celsius{{device=\"{}\",sensor=\"{}\"}} {:.2}\n",
                    reg.device_name, sensor_label, temp
                ));
            }
        }
    }

    out.push_str("\n# HELP buccaneer_fan_duty_percent Current fan duty cycle in percent\n");
    out.push_str("# TYPE buccaneer_fan_duty_percent gauge\n");
    for reg in &state.regulators {
        if let Some(last_duty) = reg.fan_history.last() {
            out.push_str(&format!(
                "buccaneer_fan_duty_percent{{device=\"{}\"}} {}\n",
                reg.name, last_duty
            ));
        }
    }

    out
}

// --- Loop Implementations ---

fn backend_loop(
    mut regulators: Vec<Regulator>,
    delta: u8,
    command_rx: Receiver<BackendCommand>,
    state_tx: Sender<AppState>,
    shared_state: Arc<RwLock<Option<AppState>>>,
    cli_target_override: Option<f32>,
    cli_delta_override: Option<u8>,
) {
    let mut tick_rate = Duration::from_secs(cli_delta_override.unwrap_or(delta) as u64);
    let mut last_tick = Instant::now();

    // Broadcast initial state snapshot immediately so TUI draws immediately
    let mut current_app_state = AppState {
        regulators: regulators
            .iter_mut()
            .map(|r| {
                let (status_text, all_temps) = match r.device.lock().unwrap().read_snapshot() {
                    Ok(snap) => (snap.format_status(), snap.temperatures),
                    Err(_) => ("-".to_string(), HashMap::new()),
                };
                RegulatorState {
                    name: r.name.clone(),
                    device_name: r.device_name.clone(),
                    target: r.controller.target,
                    temp_history: r.temp_history.clone(),
                    fan_history: r.fan_history.clone(),
                    status_text,
                    all_temperatures: all_temps,
                }
            })
            .collect(),
    };

    
    // Write to shared state lock immediately
    {
        let mut lock = shared_state.write().unwrap();
        *lock = Some(current_app_state.clone());
    }
    let _ = state_tx.send(current_app_state.clone());

    loop {
        let mut state_changed = false;
        // 1. Non-blocking check for incoming user commands from TUI or Config Watcher
        while let Ok(cmd) = command_rx.try_recv() {
            match cmd {
                BackendCommand::SetTarget {
                    regulator_idx,
                    target,
                } => {
                    if regulator_idx < regulators.len() {
                        regulators[regulator_idx].controller.target = target;
                        current_app_state.regulators[regulator_idx].target = target;
                        state_changed = true;
                    }
                }
                BackendCommand::ReloadConfig(new_config) => {
                    let delta_val = cli_delta_override.or(new_config.delta).unwrap_or(5);
                    tick_rate = Duration::from_secs(delta_val as u64);
                    
                    let global_target = cli_target_override.or(new_config.target).unwrap_or(42.0);
                    
                    for (idx, regulator) in regulators.iter_mut().enumerate() {
                        if let Some(device_cfg) = new_config.devices.iter().find(|d| match d {
                            config::DeviceConfig::HydroPlatinum { name, .. } => name == &regulator.device_name,
                            config::DeviceConfig::CommanderPro { name, .. } => name == &regulator.device_name,
                            config::DeviceConfig::CommanderCore { name, .. } => name == &regulator.device_name,
                            config::DeviceConfig::MockHydro { name, .. } => name == &regulator.device_name,
                            config::DeviceConfig::MockCommander { name, .. } => name == &regulator.device_name,
                            config::DeviceConfig::MockCommanderCore { name, .. } => name == &regulator.device_name,
                        }) {
                            let target_val = match device_cfg {
                                config::DeviceConfig::HydroPlatinum { target, .. } => {
                                    cli_target_override.or(*target).unwrap_or(global_target)
                                }
                                config::DeviceConfig::MockHydro { target, .. } => {
                                    cli_target_override.or(*target).unwrap_or(global_target)
                                }
                                config::DeviceConfig::CommanderPro { regulators, .. } => {
                                    let reg_cfg = regulators.iter().find(|r| Some(r.sensor) == regulator.sensor_index);
                                    cli_target_override.or(reg_cfg.and_then(|r| r.target)).unwrap_or(global_target)
                                }
                                config::DeviceConfig::CommanderCore { regulators, .. } => {
                                    let reg_cfg = regulators.iter().find(|r| Some(r.sensor) == regulator.sensor_index);
                                    cli_target_override.or(reg_cfg.and_then(|r| r.target)).unwrap_or(global_target)
                                }
                                config::DeviceConfig::MockCommander { regulators, .. } => {
                                    let reg_cfg = regulators.iter().find(|r| Some(r.sensor) == regulator.sensor_index);
                                    cli_target_override.or(reg_cfg.and_then(|r| r.target)).unwrap_or(global_target)
                                }
                                config::DeviceConfig::MockCommanderCore { regulators, .. } => {
                                    let reg_cfg = regulators.iter().find(|r| Some(r.sensor) == regulator.sensor_index);
                                    cli_target_override.or(reg_cfg.and_then(|r| r.target)).unwrap_or(global_target)
                                }
                            };
                            regulator.controller.target = target_val;
                            current_app_state.regulators[idx].target = target_val;
                            log::info!("Reloaded target temperature for {}: {:.2}°C", regulator.name, target_val);
                        }
                    }
                    state_changed = true;
                }
                BackendCommand::Quit => return,
            }
        }

        if state_changed {
            // Broadcast updated state immediately (fast path, no hardware reads)
            {
                let mut lock = shared_state.write().unwrap();
                *lock = Some(current_app_state.clone());
            }
            if state_tx.send(current_app_state.clone()).is_err() {
                return;
            }
        }

        // 2. Periodic operational tick to read temperatures and set speeds
        if last_tick.elapsed() >= tick_rate {
            let elapsed = last_tick.elapsed();
            for regulator in &mut regulators {
                regulator.tick(elapsed);
            }
            last_tick = Instant::now();

            // 3. Broadcast updated state snapshot (slow path, reads hardware)
            current_app_state = AppState {
                regulators: regulators
                    .iter_mut()
                    .map(|r| {
                        let (status_text, all_temps) = match r.device.lock().unwrap().read_snapshot() {
                            Ok(snap) => (snap.format_status(), snap.temperatures),
                            Err(_) => ("-".to_string(), HashMap::new()),
                        };
                        RegulatorState {
                            name: r.name.clone(),
                            device_name: r.device_name.clone(),
                            target: r.controller.target,
                            temp_history: r.temp_history.clone(),
                            fan_history: r.fan_history.clone(),
                            status_text,
                            all_temperatures: all_temps,
                        }
                    })
                    .collect(),
            };


            // Write to shared state lock for Prometheus server
            {
                let mut lock = shared_state.write().unwrap();
                *lock = Some(current_app_state.clone());
            }

            if state_tx.send(current_app_state.clone()).is_err() {
                // Frontend disconnected, shutdown backend
                return;
            }
        }

        thread::sleep(Duration::from_millis(10));
    }
}

fn watch_config_thread(
    config_path: String,
    command_tx: Sender<BackendCommand>,
) {
    let path = std::path::Path::new(&config_path);
    let parent_dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let filename = path.file_name().unwrap_or_default().to_os_string();

    let (tx, rx) = std::sync::mpsc::channel();
    
    let mut watcher = match notify::recommended_watcher(tx) {
        Ok(w) => w,
        Err(err) => {
            log::error!("Failed to create OS file watcher: {}", err);
            return;
        }
    };

    if let Err(err) = watcher.watch(parent_dir, RecursiveMode::NonRecursive) {
        log::error!("Failed to start watching parent directory: {}", err);
        return;
    }

    log::info!("OS File Watcher active on parent directory: {:?}", parent_dir);

    for res in rx {
        match res {
            Ok(event) => {
                let is_config_file = event.paths.iter().any(|p| p.file_name().unwrap_or_default() == filename);
                
                if is_config_file && matches!(event.kind, EventKind::Modify(_) | EventKind::Create(_)) {
                    log::info!("Config file modified (detected via OS events). Reloading...");
                    
                    // Wait for the filesystem to completely flush the write to disk
                    thread::sleep(Duration::from_millis(100));
                    
                    match config::Config::load_from_file(&config_path) {
                        Ok(new_config) => {
                            let _ = command_tx.send(BackendCommand::ReloadConfig(new_config));
                        }
                        Err(err) => {
                            log::error!("Failed to reload config: {}", err);
                        }
                    }
                }
            }
            Err(err) => log::error!("File watch error: {}", err),
        }
    }
}

fn frontend_loop(
    mut terminal: DefaultTerminal,
    state_rx: Receiver<AppState>,
    command_tx: Sender<BackendCommand>,
) -> Result<()> {
    let mut app_state: Option<AppState> = None;
    let mut focus = 0;

    loop {
        // 1. Non-blocking check for new state snapshot
        if let Ok(new_state) = state_rx.try_recv() {
            app_state = Some(new_state);
        }

        // 2. Render frame using stored state buffer
        if let Some(ref state) = app_state {
            terminal.draw(|frame| {
                let regulators_len = state.regulators.len();
                let constraints = vec![Constraint::Fill(1); regulators_len];
                let stripes = Layout::vertical(constraints).split(frame.area());

                for i in 0..regulators_len {
                    let [rect] = Layout::horizontal(vec![Constraint::Min(100)]).areas(stripes[i]);
                    render_regulator(frame, rect, &state.regulators[i], focus == i);
                }
            })?;
        }

        // 3. Dynamic input polling (50ms timeout for instantaneous TUI response)
        if event::poll(Duration::from_millis(50))?
            && let Event::Key(key) = event::read()?
        {
            match key.code {
                KeyCode::Char('q') => {
                    let _ = command_tx.send(BackendCommand::Quit);
                    return Ok(());
                }
                KeyCode::Tab => {
                    if let Some(ref state) = app_state {
                        focus = (focus + 1) % state.regulators.len();
                    }
                }
                KeyCode::Char('j') => {
                    if let Some(ref state) = app_state {
                        let current_target = state.regulators[focus].target;
                        let _ = command_tx.send(BackendCommand::SetTarget {
                            regulator_idx: focus,
                            target: current_target - 1.0,
                        });
                    }
                }
                KeyCode::Char('k') => {
                    if let Some(ref state) = app_state {
                        let current_target = state.regulators[focus].target;
                        let _ = command_tx.send(BackendCommand::SetTarget {
                            regulator_idx: focus,
                            target: current_target + 1.0,
                        });
                    }
                }
                _ => (),
            }
        }
    }
}

/// The application's entry point.
fn main() -> Result<()> {
    env_logger::Builder::from_env(Env::default().default_filter_or("info")).init();

    let matches = Command::new("Cooler Commander")
        .version("1.0")
        .about("Regulates fan speed according to set target temperature.")
        .args([
            Arg::new("config")
                .short('c')
                .long("config")
                .help("Path to TOML config file")
                .default_value("buccaneer.toml"),
            Arg::new("target")
                .short('t')
                .long("target")
                .help("Target temperature override (between 0 and 100)")
                .value_parser(clap::value_parser!(u8).range(0..100)),
            Arg::new("delta")
                .short('d')
                .long("delta")
                .help("Delta between operational ticks override")
                .value_parser(clap::value_parser!(u8).range(0..100)),
            Arg::new("mock")
                .short('m')
                .long("mock")
                .help("Run in mock device mode (ignores config devices)")
                .action(clap::ArgAction::SetTrue),
        ])
        .get_matches();

    let config_path = matches.get_one::<String>("config").unwrap();
    let mock_mode = *matches.get_one::<bool>("mock").unwrap();

    let config = match config::Config::load_from_file(config_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            error!("Failed to load config: {}", err);
            return Err(std::io::Error::other(err));
        }
    };

    let global_target = matches
        .get_one::<u8>("target")
        .map(|t| *t as f32)
        .or(config.target)
        .unwrap_or(42.0);

    let delta = matches
        .get_one::<u8>("delta")
        .copied()
        .or(config.delta)
        .unwrap_or(5);

    let cli_target_override = matches.get_one::<u8>("target").map(|t| *t as f32);
    let cli_delta_override = matches.get_one::<u8>("delta").copied();

    let mut regulators = Vec::new();
    let mut initialized_any = false;

    for dev_cfg in config.devices {
        match dev_cfg {
            config::DeviceConfig::HydroPlatinum {
                name,
                target,
                temp_labels,
                fan_labels,
            } => {
                if mock_mode {
                    continue;
                }
                let target_val = target.unwrap_or(global_target);
                match cooler::open_device(&name)
                    .and_then(|dev| HydroPlatinum::new(dev, temp_labels.clone(), fan_labels.clone()))
                {
                    Ok(platinum) => {
                        let s_label = temp_labels.get("temp").cloned().unwrap_or_else(|| "Liquid".to_string());
                        let f_labels = vec![
                            fan_labels.get("fan1").cloned().unwrap_or_else(|| "Top Fan".to_string()),
                            fan_labels.get("fan2").cloned().unwrap_or_else(|| "Bottom Fan".to_string()),
                            fan_labels.get("pump").cloned().unwrap_or_else(|| "Pump".to_string()),
                        ];
                        let device: Arc<Mutex<dyn CoolingDevice>> = Arc::new(Mutex::new(platinum));
                        regulators.push(Regulator::new(
                            name.clone(),
                            name.clone(),
                            None,
                            target_val,
                            device,
                            s_label,
                            f_labels,
                        ));
                        initialized_any = true;
                    }
                    Err(err) => {
                        error!("Failed to initialize Hydro Platinum '{}': {}", name, err);
                    }
                }
            }
            config::DeviceConfig::CommanderPro {
                name,
                regulators: reg_configs,
                temp_labels,
                fan_labels,
            } => {
                if mock_mode {
                    continue;
                }
                match cooler::open_device(&name)
                    .and_then(|dev| CommanderPro::new(dev, temp_labels.clone(), fan_labels.clone()))
                {
                    Ok(commander) => {
                        let device: Arc<Mutex<dyn CoolingDevice>> = Arc::new(Mutex::new(commander));
                        for reg_cfg in reg_configs {
                            let target_val = reg_cfg.target.unwrap_or(global_target);
                            let s_label = temp_labels.get(&reg_cfg.sensor.to_string()).cloned().unwrap_or_else(|| format!("Temp {}", reg_cfg.sensor));
                            let f_labels = reg_cfg.fans.iter().map(|f| fan_labels.get(&f.to_string()).cloned().unwrap_or_else(|| format!("Fan {}", f))).collect();
                            regulators.push(Regulator::new(
                                format!("{} [Sensor {}]", name, reg_cfg.sensor),
                                name.clone(),
                                Some(reg_cfg.sensor),
                                target_val,
                                device.clone(),
                                s_label,
                                f_labels,
                            ));
                        }
                        initialized_any = true;
                    }

                    Err(err) => {
                        error!("Failed to initialize Commander Pro '{}': {}", name, err);
                    }
                }
            }
            config::DeviceConfig::CommanderCore {
                name,
                has_pump,
                regulators: reg_configs,
                temp_labels,
                fan_labels,
            } => {
                if mock_mode {
                    continue;
                }
                let has_pump_val = has_pump.unwrap_or(false);
                match cooler::open_device(&name)
                    .and_then(|dev| CommanderCore::new(dev, &name, has_pump, temp_labels.clone(), fan_labels.clone()))
                {
                    Ok(commander) => {
                        let device: Arc<Mutex<dyn CoolingDevice>> = Arc::new(Mutex::new(commander));
                        for reg_cfg in reg_configs {
                            let target_val = reg_cfg.target.unwrap_or(global_target);
                            let s_label = temp_labels.get(&reg_cfg.sensor.to_string()).cloned().unwrap_or_else(|| {
                                if has_pump_val && reg_cfg.sensor == 0 { "Water Temp".to_string() } else { format!("Temp {}", if has_pump_val { reg_cfg.sensor } else { reg_cfg.sensor + 1 }) }
                            });
                            let f_labels = reg_cfg.fans.iter().map(|f| {
                                fan_labels.get(&f.to_string()).cloned().unwrap_or_else(|| {
                                    if has_pump_val && *f == 0 { "Pump Speed".to_string() } else { format!("Fan {}", if has_pump_val { *f } else { *f + 1 }) }
                                })
                            }).collect();
                            regulators.push(Regulator::new(
                                format!("{} [Sensor {}]", name, reg_cfg.sensor),
                                name.clone(),
                                Some(reg_cfg.sensor),
                                target_val,
                                device.clone(),
                                s_label,
                                f_labels,
                            ));
                        }
                        initialized_any = true;
                    }

                    Err(err) => {
                        error!("Failed to initialize Commander Core '{}': {}", name, err);
                    }
                }
            }
            config::DeviceConfig::MockHydro {
                name,
                temp,
                change_high,
                change_low,
                target,
                temp_labels,
                fan_labels,
            } => {
                let target_val = target.unwrap_or(global_target);
                let mock_device = MockHydroDevice::new(temp, change_high, change_low);
                match HydroPlatinum::new(mock_device, temp_labels.clone(), fan_labels.clone()) {
                    Ok(platinum) => {
                        let s_label = temp_labels.get("temp").cloned().unwrap_or_else(|| "Liquid".to_string());
                        let f_labels = vec![
                            fan_labels.get("fan1").cloned().unwrap_or_else(|| "Top Fan".to_string()),
                            fan_labels.get("fan2").cloned().unwrap_or_else(|| "Bottom Fan".to_string()),
                            fan_labels.get("pump").cloned().unwrap_or_else(|| "Pump".to_string()),
                        ];
                        let device: Arc<Mutex<dyn CoolingDevice>> = Arc::new(Mutex::new(platinum));
                        regulators.push(Regulator::new(
                            name.clone(),
                            name.clone(),
                            None,
                            target_val,
                            device,
                            s_label,
                            f_labels,
                        ));
                        initialized_any = true;
                    }
                    Err(err) => {
                        error!("Failed to initialize Mock Hydro '{}': {}", name, err);
                    }
                }
            }
            config::DeviceConfig::MockCommander {
                name,
                temp,
                change_high,
                change_low,
                regulators: reg_configs,
                temp_labels,
                fan_labels,
            } => {
                let mock_device = MockCommanderDevice::new(temp, change_high, change_low);
                match CommanderPro::new(mock_device, temp_labels.clone(), fan_labels.clone()) {
                    Ok(commander) => {
                        let device: Arc<Mutex<dyn CoolingDevice>> = Arc::new(Mutex::new(commander));
                        for reg_cfg in reg_configs {
                            let target_val = reg_cfg.target.unwrap_or(global_target);
                            let s_label = temp_labels.get(&reg_cfg.sensor.to_string()).cloned().unwrap_or_else(|| format!("Temp {}", reg_cfg.sensor));
                            let f_labels = reg_cfg.fans.iter().map(|f| fan_labels.get(&f.to_string()).cloned().unwrap_or_else(|| format!("Fan {}", f))).collect();
                            regulators.push(Regulator::new(
                                format!("{} [Sensor {}]", name, reg_cfg.sensor),
                                name.clone(),
                                Some(reg_cfg.sensor),
                                target_val,
                                device.clone(),
                                s_label,
                                f_labels,
                            ));
                        }
                        initialized_any = true;
                    }

                    Err(err) => {
                        error!("Failed to initialize Mock Commander '{}': {}", name, err);
                    }
                }
            }
            config::DeviceConfig::MockCommanderCore {
                name,
                has_pump,
                temp,
                change_high,
                change_low,
                regulators: reg_configs,
                temp_labels,
                fan_labels,
            } => {
                let has_pump_val = has_pump.unwrap_or(false);
                let mock_device = MockCommanderCoreDevice::new(temp, change_high, change_low);
                match CommanderCore::new(mock_device, &name, has_pump, temp_labels.clone(), fan_labels.clone()) {
                    Ok(commander) => {
                        let device: Arc<Mutex<dyn CoolingDevice>> = Arc::new(Mutex::new(commander));
                        for reg_cfg in reg_configs {
                            let target_val = reg_cfg.target.unwrap_or(global_target);
                            let s_label = temp_labels.get(&reg_cfg.sensor.to_string()).cloned().unwrap_or_else(|| {
                                if has_pump_val && reg_cfg.sensor == 0 { "Water Temp".to_string() } else { format!("Temp {}", if has_pump_val { reg_cfg.sensor } else { reg_cfg.sensor + 1 }) }
                            });
                            let f_labels = reg_cfg.fans.iter().map(|f| {
                                fan_labels.get(&f.to_string()).cloned().unwrap_or_else(|| {
                                    if has_pump_val && *f == 0 { "Pump Speed".to_string() } else { format!("Fan {}", if has_pump_val { *f } else { *f + 1 }) }
                                })
                            }).collect();
                            regulators.push(Regulator::new(
                                format!("{} [Sensor {}]", name, reg_cfg.sensor),
                                name.clone(),
                                Some(reg_cfg.sensor),
                                target_val,
                                device.clone(),
                                s_label,
                                f_labels,
                            ));
                        }
                        initialized_any = true;
                    }

                    Err(err) => {
                        error!("Failed to initialize Mock Commander Core '{}': {}", name, err);
                    }
                }
            }
        }
    }

    if mock_mode && !initialized_any {
        warn!("Mock mode active but no mock devices in config. Loading defaults.");
        let mock_hydro_device = MockHydroDevice::new(4000, 50, 30);
        let hydro = HydroPlatinum::new(mock_hydro_device, HashMap::new(), HashMap::new()).unwrap();
        let hydro_dev: Arc<Mutex<dyn CoolingDevice>> = Arc::new(Mutex::new(hydro));
        regulators.push(Regulator::new(
            "Default Mock Hydro".to_string(),
            "Default Mock Hydro".to_string(),
            None,
            global_target,
            hydro_dev,
            "Liquid".to_string(),
            vec!["Top Fan".to_string(), "Bottom Fan".to_string(), "Pump".to_string()],
        ));

        let mock_commander_device = MockCommanderDevice::new(4000, 60, 40);
        let commander =
            CommanderPro::new(mock_commander_device, HashMap::new(), HashMap::new()).unwrap();
        let cmdr_dev: Arc<Mutex<dyn CoolingDevice>> = Arc::new(Mutex::new(commander));
        regulators.push(Regulator::new(
            "Default Mock Commander [Sensor 1]".to_string(),
            "Default Mock Commander".to_string(),
            Some(1),
            global_target,
            cmdr_dev,
            "Temp 1".to_string(),
            vec!["Fan 0".to_string(), "Fan 1".to_string(), "Fan 2".to_string()],
        ));

        let mock_commander_core_device = MockCommanderCoreDevice::new(380, 60, 40);
        let commander_core = CommanderCore::new(
            mock_commander_core_device,
            "Default Mock Commander Core XT",
            Some(false),
            HashMap::new(),
            HashMap::new(),
        )
        .unwrap();
        let core_dev: Arc<Mutex<dyn CoolingDevice>> = Arc::new(Mutex::new(commander_core));
        regulators.push(Regulator::new(
            "Default Mock Commander Core XT [Sensor 0]".to_string(),
            "Default Mock Commander Core XT".to_string(),
            Some(0),
            global_target,
            core_dev,
            "Temp 1".to_string(),
            vec!["Fan 1".to_string(), "Fan 2".to_string(), "Fan 3".to_string()],
        ));
        initialized_any = true;
    }


    if !initialized_any {
        error!("No devices could be initialized. Exiting.");
        return Err(std::io::Error::other("No devices initialized"));
    }

    // Create message channels
    let (command_tx, command_rx) = mpsc::channel();
    let (state_tx, state_rx) = mpsc::channel();

    // Create shared state for HTTP server
    let shared_state = Arc::new(RwLock::new(None));

    // Spawn metrics server if enabled in config
    if config.metrics.enabled {
        let metrics_state = shared_state.clone();
        let port = config.metrics.port;
        thread::spawn(move || {
            run_metrics_server(port, metrics_state);
        });
    }

    // Spawn config file watcher thread
    let config_watcher_path = config_path.clone();
    let watcher_command_tx = command_tx.clone();
    thread::spawn(move || {
        watch_config_thread(config_watcher_path, watcher_command_tx);
    });

    // Spawn hardware controller backend thread
    let backend_state = shared_state.clone();
    thread::spawn(move || {
        backend_loop(
            regulators,
            delta,
            command_rx,
            state_tx,
            backend_state,
            cli_target_override,
            cli_delta_override,
        );
    });

    // Initialize ratatui and run real-time TUI event loop on main thread
    let terminal = ratatui::init();
    let app_result = frontend_loop(terminal, state_rx, command_tx);
    ratatui::restore();
    app_result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cooler::{DeviceSnapshot, FakeCoolingDevice};

    #[test]

    fn test_regulator_with_fake_device() {
        let mut temps = HashMap::new();
        temps.insert("Water Temp".to_string(), 45.0);
        let mut rpms = HashMap::new();
        rpms.insert("Pump Speed".to_string(), 1200);
        let snap = DeviceSnapshot {
            temperatures: temps,
            fan_rpms: rpms,
        };
        let fake = FakeCoolingDevice::new(snap);
        let device: Arc<Mutex<dyn CoolingDevice>> = Arc::new(Mutex::new(fake));
        let mut regulator = Regulator::new(
            "Test Regulator".to_string(),
            "Fake Corsair".to_string(),
            Some(0),
            40.0,
            device.clone(),
            "Water Temp".to_string(),
            vec!["Pump Speed".to_string()],
        );

        regulator.tick(Duration::from_secs(5));
        assert!(regulator.last_sane_temp == Some(45.0));
        let mut dev_lock = device.lock().unwrap();
        let snap = dev_lock.read_snapshot().unwrap();
        assert!(*snap.fan_rpms.get("Pump Speed").unwrap() > 1200);
    }
}


