use std::{
    collections::HashMap,
    io::Result,
    sync::mpsc::{self, Receiver, Sender},
    sync::{Arc, Mutex, RwLock},
    thread,
    time::{Duration, Instant},
};

use clap::{Arg, Command};
use cooler::{CoolingDevice, FanDuty};
use env_logger::Env;
use log::{error, warn};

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
mod regulator;


/// Manages a single cooling sensor and its associated thermal regulation engine on the backend.
struct Regulator {
    name: String,
    device_name: String,
    _sensor_index: Option<u8>,
    engine: crate::regulator::ThermalRegulator,

    temp_history: Vec<(f64, f64)>,
    fan_history: Vec<u64>,
    device: Arc<Mutex<dyn CoolingDevice>>,
    fan_labels: Vec<String>,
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
        let config = crate::regulator::RegulatorConfig {
            name: name.clone(),
            sensors: crate::regulator::SensorWeighting::Single(sensor_label.clone()),
            strategy: crate::regulator::RegulationStrategy::Pid {
                kp: 8.0,
                ki: 0.4,
                kd: 4.0,
                setpoint: target,
                max_integral: 50.0,
            },
            speed_floor: FanDuty::new(20).unwrap(),
            fail_safe_duty: FanDuty::new(100).unwrap(),

            sensor_timeout: Duration::from_secs(10),
            max_tick_delta: Duration::from_secs(30),
            max_slew_rate_per_sec: None,
        };
        let engine = crate::regulator::ThermalRegulator::new(config).expect("Valid default config");
        Self {
            name,
            device_name,
            _sensor_index: sensor_index,
            engine,
            temp_history: vec![],
            fan_history: vec![],
            device,
            fan_labels,
        }

    }

    /// Creates a new `Regulator` instance from a validated `RegulatorSpec`.
    pub fn from_spec(
        spec: &crate::config::RegulatorSpec,
        device_name: String,
        device: Arc<Mutex<dyn CoolingDevice>>,
    ) -> Self {
        let engine = crate::regulator::ThermalRegulator::new(spec.engine_config.clone())
            .expect("Valid config from ConfigManager");
        Self {
            name: spec.loop_id.clone(),
            device_name,
            _sensor_index: spec.sensor_index,
            engine,
            temp_history: vec![],
            fan_history: vec![],
            device,
            fan_labels: spec.fan_labels.clone(),
        }
    }


    /// Updates the regulator's state, calculates new fan duty, and records historical data.

    fn tick(&mut self, elapsed: Duration) {
        const MAX_SAMPLES: usize = 90;

        let last = self.temp_history.last().unwrap_or(&(0.0, 0.0)).0;

        let snap = match self.device.lock().unwrap().read_snapshot() {
            Ok(s) => s,
            Err(e) => {
                warn!("Failed to read snapshot from {}: {}", self.device_name, e);
                crate::cooler::DeviceSnapshot::default()
            }
        };

        let step = self.engine.step(&snap, elapsed);
        let fan_duty = step.duty.value() as u8;
        let last_fan_duty = *self.fan_history.last().unwrap_or(&20) as u8;
        if last_fan_duty != fan_duty {
            let mut duties = HashMap::new();
            for label in &self.fan_labels {
                duties.insert(label.clone(), step.duty);
            }
            if let Err(err) = self.device.lock().unwrap().apply_duties(&duties) {
                error!("Failed to set fan duty on {}: {}", self.device_name, err);
            }
        }

        if self.temp_history.len() >= MAX_SAMPLES {
            self.temp_history.remove(0);
            self.fan_history.remove(0);
        }
        let temp_val = step.effective_temp.unwrap_or(0.0);
        self.temp_history
            .push((last + 1000.0 * elapsed.as_secs_f64(), temp_val as f64));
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
    initial_delta_secs: u8,
    command_rx: Receiver<BackendCommand>,
    reload_rx: Receiver<crate::config::ConfigReloadEvent>,
    state_tx: Sender<AppState>,
    shared_state: Arc<RwLock<Option<AppState>>>,
) {
    let mut tick_rate = Duration::from_secs(initial_delta_secs as u64);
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
                    target: r.engine.target_temp(),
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

        while let Ok(event) = reload_rx.try_recv() {
            log::info!("Applying validated config reload event");
            tick_rate = event.tick_rate;
            for update in &event.updated_setpoints {
                if let Some(reg) = regulators.iter_mut().find(|r| r.name == update.loop_id) {
                    reg.engine.set_target_temp(update.new_target_temp);
                    if let Some(state_reg) = current_app_state.regulators.iter_mut().find(|r| r.name == update.loop_id) {
                        state_reg.target = update.new_target_temp;
                    }
                    log::info!("Updated setpoint for {}: {:.2}°C", reg.name, update.new_target_temp);
                }
            }
            state_changed = true;
        }

        while let Ok(cmd) = command_rx.try_recv() {
            match cmd {
                BackendCommand::SetTarget {
                    regulator_idx,
                    target,
                } => {
                    if regulator_idx < regulators.len() {
                        regulators[regulator_idx].engine.set_target_temp(target);
                        current_app_state.regulators[regulator_idx].target = target;
                        state_changed = true;
                    }
                }
                BackendCommand::Quit => return,
            }
        }

        if state_changed {
            {
                let mut lock = shared_state.write().unwrap();
                *lock = Some(current_app_state.clone());
            }
            if state_tx.send(current_app_state.clone()).is_err() {
                return;
            }
        }

        if last_tick.elapsed() >= tick_rate {
            let elapsed = last_tick.elapsed();
            for regulator in &mut regulators {
                regulator.tick(elapsed);
            }
            last_tick = Instant::now();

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
                            target: r.engine.target_temp(),
                            temp_history: r.temp_history.clone(),
                            fan_history: r.fan_history.clone(),
                            status_text,
                            all_temperatures: all_temps,
                        }
                    })
                    .collect(),
            };

            {
                let mut lock = shared_state.write().unwrap();
                *lock = Some(current_app_state.clone());
            }

            if state_tx.send(current_app_state.clone()).is_err() {
                return;
            }
        }

        thread::sleep(Duration::from_millis(10));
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
    let cli_target = matches.get_one::<u8>("target").map(|t| *t as f32);
    let cli_delta = matches.get_one::<u8>("delta").copied();

    let overrides = crate::config::CliOverrides {
        target_temp: cli_target,
        delta_secs: cli_delta,
        mock_mode,
    };

    let (initial_config, reload_rx) = match crate::config::ConfigManager::load_and_watch(config_path, overrides) {
        Ok(res) => res,
        Err(err) => {
            error!("Failed to load config: {}", err);
            return Err(std::io::Error::other(err));
        }
    };

    let mut regulators = Vec::new();
    for loop_spec in initial_config.cooling_loops {
        let device = match loop_spec.open_device() {
            Ok(dev) => dev,
            Err(err) => {
                error!("Failed to open cooling device '{}': {}", loop_spec.device_name, err);
                continue;
            }
        };
        for reg_spec in loop_spec.regulators {
            regulators.push(Regulator::from_spec(&reg_spec, loop_spec.device_name.clone(), device.clone()));
        }
    }

    if regulators.is_empty() {
        error!("No devices could be initialized. Exiting.");
        return Err(std::io::Error::other("No devices initialized"));
    }

    // Create message channels
    let (command_tx, command_rx) = mpsc::channel();
    let (state_tx, state_rx) = mpsc::channel();

    // Create shared state for HTTP server
    let shared_state = Arc::new(RwLock::new(None));

    // Spawn metrics server if enabled in config
    if initial_config.metrics_enabled {
        let metrics_state = shared_state.clone();
        let port = initial_config.metrics_port;
        thread::spawn(move || {
            run_metrics_server(port, metrics_state);
        });
    }

    // Spawn hardware controller backend thread
    let backend_state = shared_state.clone();
    let initial_delta = initial_config.tick_rate.as_secs() as u8;
    thread::spawn(move || {
        backend_loop(
            regulators,
            initial_delta,
            command_rx,
            reload_rx,
            state_tx,
            backend_state,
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
        assert_eq!(regulator.temp_history.last().unwrap().1, 45.0);
        let mut dev_lock = device.lock().unwrap();

        let snap = dev_lock.read_snapshot().unwrap();
        assert!(*snap.fan_rpms.get("Pump Speed").unwrap() > 1200);
    }
}


