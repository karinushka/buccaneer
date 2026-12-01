use crate::cooler::DeviceSnapshot;
use crate::error::BuccaneerResult;
use crate::ipc::{
    AppState, ClientMessage, RegulatorState, ServerMessage, receive_message, send_message,
};
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode},
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    symbols::Marker,
    widgets::{Axis, Block, BorderType, Chart, Dataset, Paragraph, Sparkline},
};
use std::collections::HashMap;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const RECONNECT_INTERVAL: Duration = Duration::from_secs(1);
const OPTIMISTIC_TTL: Duration = Duration::from_millis(1500);
const INPUT_POLL_TIMEOUT: Duration = Duration::from_millis(50);
const TARGET_EPSILON: f32 = 1e-3;

pub struct FrontendDashboard;

struct DashboardState {
    app_state: Option<AppState>,
    focus: usize,
    stream: Option<UnixStream>,
    rx: Option<Receiver<ServerMessage>>,
    last_connect_attempt: Option<Instant>,
    offline_msg: String,
    optimistic_targets: HashMap<usize, (f32, Instant)>,
    needs_redraw: bool,
}

impl DashboardState {
    fn new() -> Self {
        Self {
            app_state: None,
            focus: 0,
            stream: None,
            rx: None,
            last_connect_attempt: None,
            offline_msg: "Connecting to daemon...".to_string(),
            optimistic_targets: HashMap::new(),
            needs_redraw: true,
        }
    }

    fn set_offline(&mut self, reason: impl std::fmt::Display) {
        self.stream = None;
        self.rx = None;
        let msg = format!("Daemon Offline ({reason}) - Retrying every 1s...");
        if self.offline_msg != msg {
            self.offline_msg = msg;
            self.needs_redraw = true;
        }
    }

    fn maybe_reconnect(&mut self, socket_path: &str) {
        if self.stream.is_some() {
            return;
        }
        let should_try = self
            .last_connect_attempt
            .is_none_or(|t| t.elapsed() >= RECONNECT_INTERVAL);
        if !should_try {
            return;
        }
        self.last_connect_attempt = Some(Instant::now());

        let stream = match UnixStream::connect(socket_path) {
            Ok(s) => s,
            Err(e) => {
                self.set_offline(e);
                return;
            }
        };
        let reader_stream = match stream.try_clone() {
            Ok(s) => s,
            Err(e) => {
                self.set_offline(e);
                return;
            }
        };

        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(reader_stream);
            while let Ok(Some(msg)) = receive_message::<_, ServerMessage>(&mut reader) {
                if tx.send(msg).is_err() {
                    break;
                }
            }
            let _ = tx.send(ServerMessage::Error("Disconnected from daemon".to_string()));
        });

        self.stream = Some(stream);
        self.rx = Some(rx);
        if !self.offline_msg.is_empty() {
            self.offline_msg.clear();
            self.needs_redraw = true;
        }
    }

    fn poll_ipc(&mut self) {
        let mut disconnect_err = None;
        if let Some(ref rx) = self.rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    ServerMessage::StateSnapshot(state) => {
                        self.optimistic_targets.retain(|&idx, &mut (val, ts)| {
                            let expired = ts.elapsed() >= OPTIMISTIC_TTL;
                            let caught_up = state
                                .regulators
                                .get(idx)
                                .is_some_and(|r| (r.target - val).abs() < TARGET_EPSILON);
                            !expired && !caught_up
                        });
                        if state.regulators.is_empty() {
                            self.focus = 0;
                        } else {
                            self.focus = self.focus.min(state.regulators.len() - 1);
                        }
                        self.app_state = Some(state);
                        self.offline_msg.clear();
                        self.needs_redraw = true;
                    }
                    ServerMessage::Error(err) => {
                        disconnect_err = Some(err);
                        break;
                    }
                }
            }
        }
        if let Some(err) = disconnect_err {
            self.set_offline(err);
        }

        // Expire stale optimistic targets even if no new snapshot arrived yet.
        let before = self.optimistic_targets.len();
        self.optimistic_targets
            .retain(|_, &mut (_, ts)| ts.elapsed() < OPTIMISTIC_TTL);
        if self.optimistic_targets.len() != before {
            self.needs_redraw = true;
        }
    }

    fn cycle_focus(&mut self) {
        if let Some(ref state) = self.app_state
            && !state.regulators.is_empty()
        {
            self.focus = (self.focus + 1) % state.regulators.len();
            self.needs_redraw = true;
        }
    }

    fn compute_adjusted_target(&mut self, delta: f32) -> Option<(usize, f32)> {
        let state = self.app_state.as_ref()?;
        let reg = state.regulators.get(self.focus)?;
        let base = self
            .optimistic_targets
            .get(&self.focus)
            .map_or(reg.target, |&(val, _)| val);
        let new_target = (base + delta).clamp(0.0, 100.0);
        self.optimistic_targets
            .insert(self.focus, (new_target, Instant::now()));
        self.needs_redraw = true;
        Some((self.focus, new_target))
    }

    fn adjust_target(&mut self, delta: f32) {
        if self.stream.is_none() {
            return;
        }
        let Some((regulator_idx, target)) = self.compute_adjusted_target(delta) else {
            return;
        };
        if let Some(ref mut stream) = self.stream
            && let Err(err) = send_message(
                stream,
                &ClientMessage::SetTarget {
                    regulator_idx,
                    target,
                },
            )
        {
            self.set_offline(err);
        }
    }

    fn draw(&self, frame: &mut Frame) {
        let full_area = frame.area();
        let main_area = if !self.offline_msg.is_empty() {
            let [banner_rect, rest] =
                Layout::vertical([Constraint::Length(3), Constraint::Fill(1)]).areas(full_area);
            let p = Paragraph::new(self.offline_msg.as_str())
                .style(Style::default().fg(Color::Yellow).bold())
                .block(Block::bordered().title("Warning"));
            frame.render_widget(p, banner_rect);
            rest
        } else {
            full_area
        };

        if let Some(ref state) = self.app_state {
            let regulators_len = state.regulators.len();
            if regulators_len > 0 {
                let constraints = vec![Constraint::Fill(1); regulators_len];
                let stripes = Layout::vertical(constraints).split(main_area);
                for (i, reg) in state.regulators.iter().enumerate() {
                    let opt_target = self.optimistic_targets.get(&i).map(|&(val, _)| val);
                    render_regulator(
                        frame,
                        stripes[i],
                        reg,
                        &state.global_snapshot,
                        self.focus == i,
                        opt_target,
                    );
                }
            } else {
                let p = Paragraph::new("No active cooling loops found in daemon.")
                    .block(Block::bordered().title("Status"));
                frame.render_widget(p, main_area);
            }
        } else {
            let p = Paragraph::new("Waiting for data from daemon...")
                .block(Block::bordered().title("Status"));
            frame.render_widget(p, main_area);
        }
    }
}

impl FrontendDashboard {
    /// Initializes terminal and runs the resilient TUI monitoring dashboard.
    pub fn run(socket_path: &str) -> BuccaneerResult<()> {
        let terminal = ratatui::init();
        let res = Self::run_loop(terminal, socket_path);
        ratatui::restore();
        res
    }

    fn run_loop(mut terminal: DefaultTerminal, socket_path: &str) -> BuccaneerResult<()> {
        let mut dashboard = DashboardState::new();

        loop {
            dashboard.maybe_reconnect(socket_path);
            dashboard.poll_ipc();

            if dashboard.needs_redraw {
                terminal.draw(|frame| dashboard.draw(frame))?;
                dashboard.needs_redraw = false;
            }

            if event::poll(INPUT_POLL_TIMEOUT)? {
                match event::read()? {
                    Event::Key(key) => match key.code {
                        KeyCode::Char('q') => return Ok(()),
                        KeyCode::Tab => dashboard.cycle_focus(),
                        KeyCode::Char('j') => dashboard.adjust_target(-1.0),
                        KeyCode::Char('k') => dashboard.adjust_target(1.0),
                        _ => {}
                    },
                    Event::Resize(_, _) => {
                        dashboard.needs_redraw = true;
                    }
                    _ => {}
                }
            }
        }
    }
}

// --- Rendering Helpers (Frontend only) ---

fn render_regulator(
    frame: &mut Frame,
    area: Rect,
    state: &RegulatorState,
    global_snapshot: &DeviceSnapshot,
    focused: bool,
    opt_target: Option<f32>,
) {
    let border_color = if focused { Color::Blue } else { Color::White };
    let main_block = Block::bordered()
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(border_color));
    let inner = main_block.inner(area);
    frame.render_widget(main_block, area);

    let [left, right] = Layout::horizontal([Constraint::Fill(1), Constraint::Length(40)])
        .spacing(1)
        .areas(inner);
    let [left_top, left_bottom] =
        Layout::vertical([Constraint::Percentage(80), Constraint::Percentage(20)]).areas(left);

    render_temp_graph(frame, left_top, state, opt_target);
    render_fan_speed(frame, left_bottom, state);
    render_status(frame, right, state, global_snapshot);
}

fn render_status(
    frame: &mut Frame,
    rect: Rect,
    state: &RegulatorState,
    global_snapshot: &DeviceSnapshot,
) {
    let text_block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title("Status");
    let formatted = format_loop_status(state, global_snapshot);
    let paragraph = Paragraph::new(formatted.as_str())
        .left_aligned()
        .block(text_block);
    frame.render_widget(paragraph, rect);
}

fn format_loop_status(state: &RegulatorState, global_snap: &DeviceSnapshot) -> String {
    if state.associated_devices.is_empty() {
        return state.status_text.clone();
    }

    let mut lines = vec![state.status_text.clone(), String::new()];
    for dev in &state.associated_devices {
        lines.push(format!("[{dev}]"));
        let prefix = format!("{dev}/");

        let mut dev_temps: Vec<(&str, String)> = global_snap
            .temperatures
            .iter()
            .filter_map(|(k, &v)| {
                k.strip_prefix(&prefix)
                    .map(|label| (label, format!("{v:.1}°C")))
            })
            .collect();
        append_aligned_section(&mut lines, "Temps", &mut dev_temps);

        let mut dev_fans: Vec<(&str, String)> = global_snap
            .fan_rpms
            .iter()
            .filter_map(|(k, &v)| {
                k.strip_prefix(&prefix)
                    .map(|label| (label, format!("{v} RPM")))
            })
            .collect();
        append_aligned_section(&mut lines, "Fans", &mut dev_fans);

        lines.push(String::new());
    }
    lines.join("\n")
}

fn append_aligned_section(lines: &mut Vec<String>, header: &str, rows: &mut [(&str, String)]) {
    if rows.is_empty() {
        return;
    }
    rows.sort_by_key(|(label, _)| *label);
    lines.push(format!("  {header}:"));
    let max_label = rows
        .iter()
        .map(|(l, _)| l.chars().count())
        .max()
        .unwrap_or(0);
    let max_val = rows
        .iter()
        .map(|(_, v)| v.chars().count())
        .max()
        .unwrap_or(0);
    for (label, val) in rows {
        let gap = max_label - label.chars().count() + 1;
        lines.push(format!("    {label}:{:gap$}{val:>max_val$}", ""));
    }
}

fn render_fan_speed(frame: &mut Frame, rect: Rect, state: &RegulatorState) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title("Fan Speed")
        .title(format!("{}%", state.fan_history.last().unwrap_or(&0)));
    let visible_width = usize::from(block.inner(rect).width);
    let start = state.fan_history.len().saturating_sub(visible_width);
    let sparkline = Sparkline::default()
        .block(block)
        .data(&state.fan_history[start..])
        .max(100)
        .style(Style::default().fg(Color::Yellow));
    frame.render_widget(sparkline, rect);
}

fn render_temp_graph(
    frame: &mut Frame,
    rect: Rect,
    state: &RegulatorState,
    opt_target: Option<f32>,
) {
    let target = opt_target.unwrap_or(state.target);
    let y_min = f64::from((target - 10.0).max(0.0));
    let y_max = f64::from((target + 10.0).min(100.0));
    let y_min_label = format!("{y_min:.0}");
    let y_max_label = format!("{y_max:.0}");

    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title_alignment(Alignment::Right)
        .title(format!(
            "Target temperature {target:.02} °C (Loop: {})",
            state.name
        ));
    let datasets = vec![
        Dataset::default()
            .marker(Marker::Dot)
            .style(Style::default().fg(Color::Cyan))
            .data(&state.temp_history),
    ];
    let x_start = state.temp_history.first().map_or(0.0, |&(t, _)| t);
    let (x_end, last_temp) = state.temp_history.last().copied().unwrap_or((0.0, 0.0));
    let chart = Chart::new(datasets)
        .block(block)
        .x_axis(
            Axis::default()
                .style(Style::default().fg(Color::Gray))
                .bounds([x_start, 1.0 + x_end]),
        )
        .y_axis(
            Axis::default()
                .title(format!("{last_temp:.02} °C"))
                .style(Style::default().fg(Color::Cyan))
                .labels([y_min_label.into(), y_max_label.bold()])
                .bounds([y_min, y_max]),
        );
    frame.render_widget(chart, rect);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn test_tui_rendering_on_test_backend() {
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();

        let state = RegulatorState {
            name: "Front Hydro".to_string(),
            target: 40.0,
            temp_history: vec![(0.0, 38.5), (1.0, 39.0)],
            fan_history: vec![45, 50],
            status_text: "Normal: 39.0°C -> Duty 50%".to_string(),
            associated_devices: vec!["Hydro Platinum".to_string()],
        };
        let snapshot = DeviceSnapshot {
            temperatures: HashMap::from([("Hydro Platinum/Liquid".to_string(), 39.0)]),
            fan_rpms: HashMap::from([("Hydro Platinum/Top Fan".to_string(), 1200)]),
        };

        terminal
            .draw(|frame| {
                render_regulator(frame, frame.area(), &state, &snapshot, true, None);
            })
            .unwrap();

        let buffer = terminal.backend().buffer();
        assert!(!buffer.content.is_empty());
    }

    #[test]
    fn test_format_loop_status_renders_device_sections() {
        let state = RegulatorState {
            name: "GPU Loop".to_string(),
            target: 40.0,
            temp_history: vec![],
            fan_history: vec![],
            status_text: "Normal: 39.5°C -> Duty 50%".to_string(),
            associated_devices: vec!["Front Cmdr".to_string()],
        };
        let snapshot = DeviceSnapshot {
            temperatures: HashMap::from([("Front Cmdr/GPU".to_string(), 39.5)]),
            fan_rpms: HashMap::from([("Front Cmdr/Rad 1".to_string(), 1100)]),
        };

        let text = format_loop_status(&state, &snapshot);
        assert!(text.contains("Normal: 39.5°C -> Duty 50%"));
        assert!(text.contains("[Front Cmdr]"));
        assert!(text.contains("GPU: 39.5°C"));
        assert!(text.contains("Rad 1: 1100 RPM"));
    }

    #[test]
    fn test_compute_adjusted_target_clamps_bounds() {
        let mut dashboard = DashboardState::new();
        dashboard.app_state = Some(AppState {
            regulators: vec![RegulatorState {
                name: "Loop".to_string(),
                target: 100.0,
                temp_history: vec![],
                fan_history: vec![],
                status_text: String::new(),
                associated_devices: vec![],
            }],
            global_snapshot: DeviceSnapshot::default(),
        });

        assert_eq!(dashboard.compute_adjusted_target(1.0), Some((0, 100.0)));
        assert_eq!(dashboard.compute_adjusted_target(-150.0), Some((0, 0.0)));
    }

    #[test]
    fn test_fan_speed_sparkline_shows_newest_samples_when_narrow() {
        let mut history = vec![0u64; 20];
        history.extend(std::iter::repeat_n(100u64, 10));
        let state = RegulatorState {
            name: "Loop".to_string(),
            target: 40.0,
            temp_history: vec![],
            fan_history: history,
            status_text: String::new(),
            associated_devices: vec![],
        };

        // Total width 12 -> inner width 10; only the trailing 10 samples (all 100%) should render.
        let mut terminal = Terminal::new(TestBackend::new(12, 3)).unwrap();
        terminal
            .draw(|frame| render_fan_speed(frame, frame.area(), &state))
            .unwrap();
        let buffer = terminal.backend().buffer();
        for x in 1..11 {
            assert_eq!(buffer[(x, 1)].symbol(), "█");
        }
    }
}
