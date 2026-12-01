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

pub struct FrontendDashboard;

impl FrontendDashboard {
    /// Initializes terminal and runs the resilient TUI monitoring dashboard.
    pub fn run(socket_path: &str) -> BuccaneerResult<()> {
        let terminal = ratatui::init();
        let res = Self::run_loop(terminal, socket_path);
        ratatui::restore();
        res
    }

    fn run_loop(mut terminal: DefaultTerminal, socket_path: &str) -> BuccaneerResult<()> {
        let mut app_state: Option<AppState> = None;
        let mut focus = 0;
        let mut stream_opt: Option<UnixStream> = None;
        let mut rx_opt: Option<Receiver<ServerMessage>> = None;
        let mut last_connect_attempt = Instant::now() - Duration::from_secs(5); // Try immediately
        let mut offline_msg = "Connecting to daemon...".to_string();
        let mut optimistic_targets: HashMap<usize, (f32, Instant)> = HashMap::new();

        loop {
            // Step 1: Resilient Reconnection Loop
            if stream_opt.is_none() && last_connect_attempt.elapsed() >= Duration::from_secs(1) {
                last_connect_attempt = Instant::now();
                match UnixStream::connect(socket_path) {
                    Ok(mut stream) => {
                        let stream_clone = stream.try_clone().unwrap();
                        let (tx, rx) = mpsc::channel();
                        thread::spawn(move || {
                            let mut reader = BufReader::new(stream_clone);
                            while let Ok(Some(msg)) =
                                receive_message::<_, ServerMessage>(&mut reader)
                            {
                                if tx.send(msg).is_err() {
                                    break;
                                }
                            }
                            let _ = tx
                                .send(ServerMessage::Error("Disconnected from daemon".to_string()));
                        });

                        // Request immediate state broadcast
                        let _ = send_message(&mut stream, &ClientMessage::GetState);
                        stream_opt = Some(stream);
                        rx_opt = Some(rx);
                        offline_msg = String::new();
                    }
                    Err(e) => {
                        offline_msg = format!("Daemon Offline ({}) - Retrying every 1s...", e);
                    }
                }
            }

            // Step 2: Read non-blocking from background IPC thread
            let mut disconnect_err = None;
            if let Some(ref rx) = rx_opt {
                while let Ok(msg) = rx.try_recv() {
                    match msg {
                        ServerMessage::StateSnapshot(state) => {
                            optimistic_targets.retain(|&idx, entry| {
                                let (val, ts) = *entry;
                                let expired = ts.elapsed() >= Duration::from_millis(1500);
                                let caught_up = idx < state.regulators.len()
                                    && state.regulators[idx].target == val;
                                !expired && !caught_up
                            });
                            app_state = Some(state);
                            offline_msg = String::new();
                        }
                        ServerMessage::Error(err) => {
                            disconnect_err = Some(err);
                            break;
                        }
                    }
                }
            }
            if let Some(err) = disconnect_err {
                stream_opt = None;
                rx_opt = None;
                offline_msg = format!("Daemon Offline ({}) - Retrying every 1s...", err);
            }

            // Step 3: Draw TUI Frame
            terminal.draw(|frame| {
                let full_area = frame.area();
                let main_area = if !offline_msg.is_empty() {
                    let [banner_rect, rest] =
                        Layout::vertical([Constraint::Length(3), Constraint::Fill(1)])
                            .areas(full_area);
                    let p = Paragraph::new(offline_msg.clone())
                        .style(Style::default().fg(Color::Yellow).bold())
                        .block(Block::bordered().title("Warning"));
                    frame.render_widget(p, banner_rect);
                    rest
                } else {
                    full_area
                };

                if let Some(ref state) = app_state {
                    let regulators_len = state.regulators.len();
                    if regulators_len > 0 {
                        let constraints = vec![Constraint::Fill(1); regulators_len];
                        let stripes = Layout::vertical(constraints).split(main_area);
                        for i in 0..regulators_len {
                            let opt_target = optimistic_targets.get(&i).map(|&(val, _)| val);
                            render_regulator(
                                frame,
                                stripes[i],
                                &state.regulators[i],
                                focus == i,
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
            })?;

            // Step 4: Dynamic keyboard input polling (50ms timeout)
            if event::poll(Duration::from_millis(50))?
                && let Event::Key(key) = event::read()?
            {
                match key.code {
                    KeyCode::Char('q') => {
                        // Closing TUI exits client cleanly without shutting down daemon!
                        return Ok(());
                    }
                    KeyCode::Tab => {
                        if let Some(ref state) = app_state
                            && !state.regulators.is_empty()
                        {
                            focus = (focus + 1) % state.regulators.len();
                        }
                    }
                    KeyCode::Char('j') => {
                        if let (Some(stream), Some(state)) = (&mut stream_opt, &app_state)
                            && focus < state.regulators.len()
                        {
                            let current_base = optimistic_targets
                                .get(&focus)
                                .map(|&(val, _)| val)
                                .unwrap_or(state.regulators[focus].target);
                            let new_target = current_base - 1.0;
                            optimistic_targets.insert(focus, (new_target, Instant::now()));

                            let _ = send_message(
                                stream,
                                &ClientMessage::SetTarget {
                                    regulator_idx: focus,
                                    target: new_target,
                                },
                            );
                        }
                    }
                    KeyCode::Char('k') => {
                        if let (Some(stream), Some(state)) = (&mut stream_opt, &app_state)
                            && focus < state.regulators.len()
                        {
                            let current_base = optimistic_targets
                                .get(&focus)
                                .map(|&(val, _)| val)
                                .unwrap_or(state.regulators[focus].target);
                            let new_target = current_base + 1.0;
                            optimistic_targets.insert(focus, (new_target, Instant::now()));

                            let _ = send_message(
                                stream,
                                &ClientMessage::SetTarget {
                                    regulator_idx: focus,
                                    target: new_target,
                                },
                            );
                        }
                    }

                    _ => (),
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
    focused: bool,
    opt_target: Option<f32>,
) {
    let border_color = if focused { Color::Blue } else { Color::White };
    let main_block = Block::bordered()
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(border_color));
    let inner = main_block.inner(area);
    frame.render_widget(main_block, area);

    let [left, right] =
        Layout::horizontal(vec![Constraint::Fill(1), Constraint::Length(40)]).areas(inner);

    let [left_top, left_bottom] =
        Layout::vertical(vec![Constraint::Percentage(80), Constraint::Percentage(20)]).areas(left);

    render_temp_graph(frame, left_top, state, opt_target);
    render_fan_speed(frame, left_bottom, state);
    render_status(frame, right, state);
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

fn render_temp_graph(
    frame: &mut Frame,
    rect: Rect,
    state: &RegulatorState,
    opt_target: Option<f32>,
) {
    let target = opt_target.unwrap_or(state.target);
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

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::collections::HashMap;

    #[test]
    fn test_tui_rendering_on_test_backend() {
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();

        let mut temps = HashMap::new();
        temps.insert("Liquid".to_string(), 38.5);

        let state = RegulatorState {
            name: "Front Hydro".to_string(),
            device_name: "Hydro Platinum".to_string(),
            target: 40.0,
            temp_history: vec![(0.0, 38.5), (1.0, 39.0)],
            fan_history: vec![45, 50],
            status_text: "OK".to_string(),
            all_temperatures: temps,
        };

        terminal
            .draw(|frame| {
                render_regulator(frame, frame.area(), &state, true, None);
            })
            .unwrap();

        let buffer = terminal.backend().buffer();
        assert!(!buffer.content.is_empty());
    }
}
