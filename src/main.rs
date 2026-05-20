use std::{
    collections::HashMap,
    io::Result,
    time::{Duration, Instant},
};

use clap::{Arg, Command};
use commander_pro::{CommanderPro, MockCommanderDevice};
use cooler::Sensor;
use env_logger::Env;
use hydro_platinum::{HydroPlatinum, MockHydroDevice};
use log::{error, warn};
use ratatui::{
    crossterm::event::{self, Event, KeyCode},
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    symbols::Marker,
    widgets::{Axis, Block, BorderType, Chart, Dataset, Paragraph, Sparkline},
    DefaultTerminal, Frame,
};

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
    ///
    /// Initializes PID gains (`p_value`, `d_value`, `i_value`) and internal state.
    ///
    /// # Arguments
    /// * `target` - The desired target temperature.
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

    /// Calculates the control output based on the current input, elapsed time, and PID parameters.
    ///
    /// The output is clamped between 0.0 and 1.0.
    ///
    /// # Arguments
    /// * `input` - The current measured temperature.
    /// * `passed` - The duration that has passed since the last control calculation.
    ///
    /// # Returns
    /// The calculated control output, typically representing a fan duty ratio (0.0 to 1.0).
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

/// Manages a single cooling sensor and its associated PID controller, handling rendering and updates.
struct Regulator {
    controller: PIDController,
    temp_history: Vec<(f64, f64)>,
    fan_history: Vec<u64>,
    sensor: Box<dyn Sensor>,
    last_sane_temp: Option<f32>,
}

impl Regulator {
    /// Creates a new `Regulator` instance.
    ///
    /// # Arguments
    /// * `target` - The target temperature for the PID controller.
    /// * `sensor` - A boxed `Sensor` trait object representing the cooling device's sensor.
    pub fn new(target: f32, sensor: Box<dyn Sensor>) -> Self {
        Self {
            controller: PIDController::new(target),
            temp_history: vec![],
            fan_history: vec![],
            sensor,
            last_sane_temp: None,
        }
    }

    /// Renders the regulator's status, temperature graph, and fan speed sparkline to the TUI frame.
    ///
    /// # Arguments
    /// * `frame` - The `ratatui::Frame` to draw on.
    /// * `area` - The `Rect` representing the drawing area for this regulator.
    /// * `focused` - A boolean indicating if this regulator is currently focused in the UI.
    pub fn render(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        let border_color = if focused { Color::Blue } else { Color::White };
        let main_block = Block::bordered()
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(border_color));
        let inner = main_block.inner(area);
        frame.render_widget(main_block, area);

        let [top, bottom] =
            Layout::vertical(vec![Constraint::Percentage(80), Constraint::Percentage(20)])
                .areas(inner);
        let bottom_split: [Rect; 2] =
            Layout::horizontal(vec![Constraint::Fill(4), Constraint::Min(20)]).areas(bottom);

        self.render_temp_graph(frame, top);
        self.render_fan_speed(frame, bottom_split[0]);
        self.render_status(frame, bottom_split[1]);
    }

    /// Renders the detailed status block using the `Sensor::get_status` method.
    ///
    /// # Arguments
    /// * `frame` - The `ratatui::Frame` to draw on.
    /// * `rect` - The `Rect` for the status block.
    fn render_status(&mut self, frame: &mut Frame, rect: Rect) {
        let text_block = Block::bordered().border_type(BorderType::Rounded).title("Status");
        let status = self.sensor.get_status();
        let paragraph = Paragraph::new(status).left_aligned().block(text_block);
        frame.render_widget(paragraph, rect);
    }

    /// Renders a sparkline graph of historical fan speeds.
    ///
    /// # Arguments
    /// * `frame` - The `ratatui::Frame` to draw on.
    /// * `rect` - The `Rect` for the fan speed sparkline.
    fn render_fan_speed(&self, frame: &mut Frame, rect: Rect) {
        let block = Block::bordered().border_type(BorderType::Rounded).title("Fan Speed");
        let sparkline = Sparkline::default()
            .block(block.title(format!("{}%", self.fan_history.last().unwrap_or(&0))))
            .data(&self.fan_history)
            .max(100)
            .style(Style::default().fg(Color::Yellow));
        frame.render_widget(sparkline, rect);
    }

    /// Renders a chart displaying the historical temperature readings.
    ///
    /// # Arguments
    /// * `frame` - The `ratatui::Frame` to draw on.
    /// * `rect` - The `Rect` for the temperature graph.
    fn render_temp_graph(&self, frame: &mut Frame, rect: Rect) {
        let target = self.controller.target;
        let y_min = (target - 10.0).max(0.0) as f64;
        let y_max = (target + 10.0).min(100.0) as f64;
        let y_min_label = format!("{:.0}", y_min);
        let y_max_label = format!("{:.0}", y_max);

        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title_alignment(Alignment::Right)
            .title(format!("Target temperature {:.02} °C", target));
        let datasets = vec![Dataset::default()
            // .name("data2")
            .marker(Marker::Dot)
            .style(Style::default().fg(Color::Cyan))
            .data(&self.temp_history)];
        let chart = Chart::new(datasets)
            .block(block)
            .x_axis(Axis::default().style(Style::default().fg(Color::Gray)).bounds([
                self.temp_history.first().unwrap_or(&(0.0, 0.0)).0,
                1.0 + self.temp_history.last().unwrap_or(&(0.0, 0.0)).0,
            ]))
            .y_axis(
                Axis::default()
                    .title(format!("{:.02} °C", self.temp_history.last().unwrap_or(&(0.0, 0.0)).1))
                    .style(Style::default().fg(Color::Cyan))
                    .labels([y_min_label.into(), y_max_label.bold()])
                    .bounds([y_min, y_max]),
            );
        frame.render_widget(chart, rect);
    }

    /// Updates the regulator's state, calculates new fan duty, and records historical data.
    ///
    /// This method should be called periodically (e.g., on each application tick).
    ///
    /// # Arguments
    /// * `elapsed` - The duration that has passed since the last tick.
    fn tick(&mut self, elapsed: Duration) {
        const MAX_SAMPLES: usize = 90;

        let last = self.temp_history.last().unwrap_or(&(0.0, 0.0)).0;
        
        let temp_reading = self.sensor.get_temperature();
        let temp = match temp_reading {
            Ok(t) if t > 0.0 => {
                self.last_sane_temp = Some(t);
                t
            }
            Ok(t) => {
                if let Some(cached) = self.last_sane_temp {
                    warn!("Insane temperature reading ({:.2}°C). Using cached value: {:.2}°C", t, cached);
                    cached
                } else {
                    error!("Insane temperature reading ({:.2}°C) and no cached value available. Falling back to target: {:.2}°C", t, self.controller.target);
                    self.controller.target
                }
            }
            Err(err) => {
                if let Some(cached) = self.last_sane_temp {
                    warn!("Failed to read temperature ({}). Using cached value: {:.2}°C", err, cached);
                    cached
                } else {
                    error!("Failed to read temperature ({}) and no cached value available. Falling back to target: {:.2}°C", err, self.controller.target);
                    self.controller.target
                }
            }
        };

        // Always run the fans at 20% base speed.
        let fan_duty = ((0.2 + 0.8 * self.controller.control(temp, elapsed)) * 100.0) as u8;
        let last_fan_duty = *self.fan_history.last().unwrap_or(&20) as u8;
        if last_fan_duty != fan_duty
            && let Err(err) = self.sensor.set_fan_duty(fan_duty) {
                error!("Failed to set fan duty: {}", err);
            }

        if self.temp_history.len() >= MAX_SAMPLES {
            self.temp_history.remove(0);
            self.fan_history.remove(0);
        }
        self.temp_history.push((last + 1000.0 * elapsed.as_secs_f64(), temp as f64));
        self.fan_history.push(fan_duty as u64);
    }
}

/// The main application struct, holding multiple `Regulator` instances and managing the TUI loop.
struct App {
    delta: u8,
    regulators: Vec<Regulator>,
    focus: usize,
}

impl App {
    /// Draws all `Regulator` instances to the terminal frame.
    ///
    /// # Arguments
    /// * `frame` - The `ratatui::Frame` to draw on.
    fn draw(&mut self, frame: &mut Frame) {
        let constraints: Vec<Constraint> = (0..self.regulators.len())
            .map(|_| Constraint::Fill(1))
            .collect();
        let stripes = Layout::vertical(constraints).split(frame.area());
        for i in 0..self.regulators.len() {
            let [rect] = Layout::horizontal(vec![Constraint::Min(100)]).areas(stripes[i]);
            self.regulators[i].render(frame, rect, self.focus == i);
        }
    }

    /// Runs the main application loop, handling TUI rendering, event polling, and regulator updates.
    ///
    /// # Arguments
    /// * `terminal` - The `DefaultTerminal` instance for TUI interaction.
    ///
    /// # Returns
    /// A `Result` indicating success or an I/O error if the TUI operations fail.
    fn run(mut self, mut terminal: DefaultTerminal) -> Result<()> {
        let tick_rate = Duration::from_secs(self.delta as u64);
        // let tick_rate = Duration::from_millis(500);
        let mut last_tick = Instant::now();
        loop {
            terminal.draw(|frame| self.draw(frame))?;

            let timeout = tick_rate.saturating_sub(last_tick.elapsed());
            if event::poll(timeout)?
                && let Event::Key(key) = event::read()? {
                    match key.code {
                        KeyCode::Char('q') => {
                            return Ok(());
                        }
                        KeyCode::Tab => {
                            self.focus = (self.focus + 1) % self.regulators.len();
                        }
                        KeyCode::Char('j') => {
                            self.regulators[self.focus].controller.target -= 1.0;
                        }
                        KeyCode::Char('k') => {
                            self.regulators[self.focus].controller.target += 1.0;
                        }

                        _ => (),
                    }
                }
            if last_tick.elapsed() >= tick_rate {
                self.regulators
                    .iter_mut()
                    .for_each(|regulator| regulator.tick(last_tick.elapsed()));
                last_tick = Instant::now();
            }
        }
    }
}

/// The application's entry point.
///
/// Initializes logging, parses command-line arguments, sets up cooling devices (real or mock),
/// creates `Regulator` instances, and starts the TUI application loop.
///
/// # Returns
/// An `io::Result` indicating the overall success or failure of the application.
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
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, err));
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

    let mut regulators = Vec::new();
    let mut initialized_any = false;

    for dev_cfg in config.devices {
        match dev_cfg {
            config::DeviceConfig::HydroPlatinum { name, target, temp_labels, fan_labels } => {
                if mock_mode {
                    continue;
                }
                let target_val = target.unwrap_or(global_target);
                match cooler::open_device(&name).and_then(|dev| HydroPlatinum::new(dev, temp_labels, fan_labels)) {
                    Ok(platinum) => {
                        regulators.push(Regulator::new(target_val, Box::new(platinum)));
                        initialized_any = true;
                    }
                    Err(err) => {
                        error!("Failed to initialize Hydro Platinum '{}': {}", name, err);
                    }
                }
            }
            config::DeviceConfig::CommanderPro { name, regulators: reg_configs, temp_labels, fan_labels } => {
                if mock_mode {
                    continue;
                }
                match cooler::open_device(&name).and_then(|dev| CommanderPro::new(dev, temp_labels, fan_labels)) {
                    Ok(commander) => {
                        for reg_cfg in reg_configs {
                            let target_val = reg_cfg.target.unwrap_or(global_target);
                            let sensor = commander.get_sensor(reg_cfg.sensor, reg_cfg.fans);
                            regulators.push(Regulator::new(target_val, sensor));
                        }
                        initialized_any = true;
                    }
                    Err(err) => {
                        error!("Failed to initialize Commander Pro '{}': {}", name, err);
                    }
                }
            }
            config::DeviceConfig::MockHydro { name, temp, change_high, change_low, target, temp_labels, fan_labels } => {
                let target_val = target.unwrap_or(global_target);
                let mock_device = MockHydroDevice::new(temp, change_high, change_low);
                match HydroPlatinum::new(mock_device, temp_labels, fan_labels) {
                    Ok(platinum) => {
                        regulators.push(Regulator::new(target_val, Box::new(platinum)));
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
                match CommanderPro::new(mock_device, temp_labels, fan_labels) {
                    Ok(commander) => {
                        for reg_cfg in reg_configs {
                            let target_val = reg_cfg.target.unwrap_or(global_target);
                            let sensor = commander.get_sensor(reg_cfg.sensor, reg_cfg.fans);
                            regulators.push(Regulator::new(target_val, sensor));
                        }
                        initialized_any = true;
                    }
                    Err(err) => {
                        error!("Failed to initialize Mock Commander '{}': {}", name, err);
                    }
                }
            }
        }
    }

    if mock_mode && !initialized_any {
        warn!("Mock mode active but no mock devices in config. Loading defaults.");
        let mock_hydro_device = MockHydroDevice::new(4000, 50, 30);
        let hydro = HydroPlatinum::new(mock_hydro_device, HashMap::new(), HashMap::new()).unwrap();
        regulators.push(Regulator::new(global_target, Box::new(hydro)));

        let mock_commander_device = MockCommanderDevice::new(4000, 60, 40);
        let commander = CommanderPro::new(mock_commander_device, HashMap::new(), HashMap::new()).unwrap();
        regulators.push(Regulator::new(global_target, commander.get_sensor(1, vec![0, 1, 2])));
        initialized_any = true;
    }

    if !initialized_any {
        error!("No devices could be initialized. Exiting.");
        return Err(std::io::Error::other("No devices initialized"));
    }

    let terminal = ratatui::init();
    let app = App { delta, regulators, focus: 0 };
    let app_result = app.run(terminal);
    ratatui::restore();
    app_result
}
