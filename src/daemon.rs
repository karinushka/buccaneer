use crate::config::{ConfigReloadEvent, InitialConfig, RegulatorSpec};
use crate::cooler::CoolingDevice;
use crate::error::{BuccaneerError, BuccaneerResult};
use crate::ipc::{
    AppState, ClientMessage, RegulatorState, ServerMessage, bind_socket, receive_message,
    send_message,
};
use crate::telemetry::MetricsServer;
use log::{error, info, warn};
use std::collections::HashMap;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

/// Manages a single cooling sensor and its associated thermal regulation engine on the backend.
pub struct Regulator {
    pub name: String,
    pub device_name: String,
    pub _sensor_index: Option<u8>,
    pub engine: crate::regulator::ThermalRegulator,
    pub temp_history: Vec<(f64, f64)>,
    pub fan_history: Vec<u64>,
    pub device: Arc<Mutex<dyn CoolingDevice>>,
    pub fan_labels: Vec<String>,
}

impl Regulator {
    /// Creates a new `Regulator` instance from a validated `RegulatorSpec`.
    pub fn from_spec(
        spec: &RegulatorSpec,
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
    pub fn tick(&mut self, elapsed: Duration) {
        const MAX_SAMPLES: usize = 90;

        let last_time = self.temp_history.last().unwrap_or(&(0.0, 0.0)).0;

        let snap = match self.device.lock().unwrap().read_snapshot() {
            Ok(s) => s,
            Err(e) => {
                warn!("Failed to read snapshot from {}: {}", self.device_name, e);
                crate::cooler::DeviceSnapshot::default()
            }
        };

        let step = self.engine.step(&snap, elapsed);
        let fan_duty = step.duty.value() as u8;
        let last_fan_duty = self.fan_history.last().copied();

        if last_fan_duty.is_none() || last_fan_duty.unwrap() as u8 != fan_duty {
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
            .push((last_time + 1000.0 * elapsed.as_secs_f64(), temp_val as f64));
        self.fan_history.push(fan_duty as u64);
    }
}

pub struct ThermalDaemon;

impl ThermalDaemon {
    /// Starts the backend daemon server, binding the UNIX socket, starting metrics, and running the control loop.
    pub fn run(
        initial_config: InitialConfig,
        reload_rx: Receiver<ConfigReloadEvent>,
        socket_path: &str,
        debug_mode: bool,
    ) -> BuccaneerResult<()> {
        let mut regulators = Vec::new();
        for loop_spec in initial_config.cooling_loops {
            let device = match loop_spec.open_device() {
                Ok(dev) => dev,
                Err(err) => {
                    error!(
                        "Failed to open cooling device '{}': {}",
                        loop_spec.device_name, err
                    );
                    continue;
                }
            };
            for reg_spec in loop_spec.regulators {
                regulators.push(Regulator::from_spec(
                    &reg_spec,
                    loop_spec.device_name.clone(),
                    device.clone(),
                ));
            }
        }

        if regulators.is_empty() {
            error!("No devices could be initialized. Exiting.");
            return Err(BuccaneerError::Config("No devices initialized".to_string()));
        }

        // Shared state for Prometheus server
        let shared_state: Arc<RwLock<Option<AppState>>> = Arc::new(RwLock::new(None));

        // Start Prometheus HTTP server if enabled
        let _metrics_server = if initial_config.metrics_enabled {
            Some(MetricsServer::start(
                initial_config.metrics_port,
                shared_state.clone(),
            )?)
        } else {
            None
        };

        // Bind UNIX domain socket
        let listener = bind_socket(socket_path)?;
        let clients: Arc<Mutex<Vec<UnixStream>>> = Arc::new(Mutex::new(Vec::new()));
        let (command_tx, command_rx) = mpsc::channel();

        // Spawn socket accept thread
        let clients_clone = clients.clone();
        let command_tx_clone = command_tx.clone();
        let shared_state_clone = shared_state.clone();
        thread::spawn(move || {
            for stream_res in listener.incoming() {
                match stream_res {
                    Ok(mut stream) => {
                        info!("New client connected to UNIX socket");
                        // Send initial state immediately if available
                        {
                            let lock = shared_state_clone.read().unwrap();
                            if let Some(ref state) = *lock {
                                let _ = send_message(
                                    &mut stream,
                                    &ServerMessage::StateSnapshot(state.clone()),
                                );
                            }
                        }
                        if let Ok(stream_clone) = stream.try_clone() {
                            clients_clone.lock().unwrap().push(stream_clone);
                        }
                        let tx = command_tx_clone.clone();
                        thread::spawn(move || {
                            let mut reader = BufReader::new(stream);
                            while let Ok(Some(msg)) =
                                receive_message::<_, ClientMessage>(&mut reader)
                            {
                                let _ = tx.send(msg);
                            }
                            info!("Client disconnected");
                        });
                    }
                    Err(e) => {
                        warn!("Error accepting client connection: {}", e);
                    }
                }
            }
        });

        // Run operational control loop
        let mut tick_rate = initial_config.tick_rate;
        let mut last_tick = Instant::now();

        // Broadcast initial state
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

        {
            let mut lock = shared_state.write().unwrap();
            *lock = Some(current_app_state.clone());
        }

        if debug_mode {
            info!(
                "[DEBUG] Initial state initialized with {} cooling loops",
                current_app_state.regulators.len()
            );
        }

        loop {
            let mut state_changed = false;

            // Handle config file reloads
            while let Ok(event) = reload_rx.try_recv() {
                info!("Applying validated config reload event");
                tick_rate = event.tick_rate;
                for update in &event.updated_setpoints {
                    if let Some(reg) = regulators.iter_mut().find(|r| r.name == update.loop_id) {
                        reg.engine.set_target_temp(update.new_target_temp);
                        if let Some(state_reg) = current_app_state
                            .regulators
                            .iter_mut()
                            .find(|r| r.name == update.loop_id)
                        {
                            state_reg.target = update.new_target_temp;
                        }
                        info!(
                            "Updated setpoint for {}: {:.2}°C",
                            reg.name, update.new_target_temp
                        );
                    }
                }
                state_changed = true;
            }

            // Handle IPC commands from TUI clients
            while let Ok(cmd) = command_rx.try_recv() {
                match cmd {
                    ClientMessage::SetTarget {
                        regulator_idx,
                        target,
                    } => {
                        if regulator_idx < regulators.len() {
                            regulators[regulator_idx].engine.set_target_temp(target);
                            current_app_state.regulators[regulator_idx].target = target;
                            state_changed = true;
                            if debug_mode {
                                info!(
                                    "[DEBUG] Client set target for loop {} to {:.2}°C",
                                    regulator_idx, target
                                );
                            }
                        }
                    }
                    ClientMessage::GetState => {
                        state_changed = true; // Force broadcast
                    }
                    ClientMessage::Quit => {
                        info!("Received Quit command from client. Shutting down daemon.");
                        return Ok(());
                    }
                }
            }

            if state_changed {
                {
                    let mut lock = shared_state.write().unwrap();
                    *lock = Some(current_app_state.clone());
                }
                // Broadcast to all connected clients
                let mut clients_lock = clients.lock().unwrap();
                clients_lock.retain_mut(|client_stream| {
                    send_message(
                        client_stream,
                        &ServerMessage::StateSnapshot(current_app_state.clone()),
                    )
                    .is_ok()
                });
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
                            let (status_text, all_temps) =
                                match r.device.lock().unwrap().read_snapshot() {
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

                if debug_mode {
                    for reg in &current_app_state.regulators {
                        info!(
                            "[DEBUG] {}: Target={:.1}°C | {}",
                            reg.name, reg.target, reg.status_text
                        );
                    }
                }

                // Broadcast to all connected clients
                let mut clients_lock = clients.lock().unwrap();
                clients_lock.retain_mut(|client_stream| {
                    send_message(
                        client_stream,
                        &ServerMessage::StateSnapshot(current_app_state.clone()),
                    )
                    .is_ok()
                });
            }

            thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cooler::{DeviceSnapshot, FakeCoolingDevice, FanDuty};

    use crate::regulator::{RegulationStrategy, RegulatorConfig, SensorWeighting};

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

        let engine_config = RegulatorConfig {
            name: "Test Loop".to_string(),
            sensors: SensorWeighting::Single("Water Temp".to_string()),
            strategy: RegulationStrategy::Pid {
                kp: 8.0,
                ki: 0.4,
                kd: 4.0,
                setpoint: 40.0,
                max_integral: 50.0,
            },
            speed_floor: FanDuty::new(20).unwrap(),
            fail_safe_duty: FanDuty::new(100).unwrap(),
            sensor_timeout: Duration::from_secs(10),
            max_tick_delta: Duration::from_secs(30),
            max_slew_rate_per_sec: None,
        };

        let spec = RegulatorSpec {
            loop_id: "Test Loop".to_string(),
            sensor_index: Some(0),
            target_temp: 40.0,
            fan_labels: vec!["Pump Speed".to_string()],
            engine_config,
        };

        let mut regulator = Regulator::from_spec(&spec, "Fake Corsair".to_string(), device.clone());
        regulator.tick(Duration::from_secs(5));

        assert_eq!(regulator.temp_history.last().unwrap().1, 45.0);
        let mut dev_lock = device.lock().unwrap();
        let snap = dev_lock.read_snapshot().unwrap();
        assert!(*snap.fan_rpms.get("Pump Speed").unwrap() > 1200);
    }
}
