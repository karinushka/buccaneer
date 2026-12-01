use crate::config::{ConfigReloadEvent, InitialConfig, LoopSpec};
use crate::cooler::CoolingDevice;
use crate::error::{BuccaneerError, BuccaneerResult};
use crate::ipc::{
    AppState, ClientMessage, RegulatorState, ServerMessage, bind_socket, receive_message,
    send_message,
};
use crate::telemetry::MetricsServer;
use log::{debug, error, info, warn};
use std::collections::HashMap;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

/// Manages a single decoupled thermal regulation loop on the backend.
pub struct Regulator {
    pub name: String,
    pub engine: crate::regulator::ThermalRegulator,
    pub temp_history: Vec<(f64, f64)>,
    pub fan_history: Vec<u64>,
    pub fan_targets: Vec<String>, // e.g. ["Front Commander/Radiator Fan"]
    pub sensors: Vec<String>,     // Configured sensor addresses
}

impl Regulator {
    /// Creates a new `Regulator` loop from a validated `LoopSpec`.
    pub fn from_spec(spec: &LoopSpec) -> Self {
        let engine = crate::regulator::ThermalRegulator::new(spec.engine_config.clone())
            .expect("Valid config from ConfigManager");
        Self {
            name: spec.name.clone(),
            engine,
            temp_history: vec![],
            fan_history: vec![],
            fan_targets: spec.fans.clone(),
            sensors: spec.sensors.clone(),
        }
    }

    /// Evaluates the regulator loop using the global snapshot, updates historical buffers,
    /// and returns the regulation step.
    pub fn tick(
        &mut self,
        global_snapshot: &crate::cooler::DeviceSnapshot,
        elapsed: Duration,
    ) -> crate::regulator::RegulationStep {
        const MAX_SAMPLES: usize = 90;

        let last_time = self.temp_history.last().unwrap_or(&(0.0, 0.0)).0;

        let step = self.engine.step(global_snapshot, elapsed);
        let fan_duty = step.duty.value();

        if self.temp_history.len() >= MAX_SAMPLES {
            self.temp_history.remove(0);
            self.fan_history.remove(0);
        }

        let temp_val = step.effective_temp.unwrap_or(0.0);
        self.temp_history
            .push((last_time + 1000.0 * elapsed.as_secs_f64(), temp_val as f64));
        self.fan_history.push(fan_duty as u64);

        step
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
        let mut devices = HashMap::new();
        for dev_spec in initial_config.devices {
            match dev_spec.open_device() {
                Ok(dev) => {
                    devices.insert(dev_spec.name.clone(), dev);
                }
                Err(err) => {
                    error!("Failed to open device '{}': {}", dev_spec.name, err);
                }
            }
        }

        if devices.is_empty() {
            error!("No devices could be initialized. Exiting.");
            return Err(BuccaneerError::Config("No devices initialized".to_string()));
        }

        let mut regulators: Vec<Regulator> = initial_config
            .loops
            .iter()
            .map(Regulator::from_spec)
            .collect();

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

        // Helper to collect a global snapshot from all devices
        let get_global_snapshot = |devices_map: &HashMap<String, Arc<Mutex<dyn CoolingDevice>>>| -> crate::cooler::DeviceSnapshot {
            let mut global = crate::cooler::DeviceSnapshot::default();
            for (dev_name, dev) in devices_map {
                if let Ok(snap) = dev.lock().unwrap().read_snapshot() {
                    for (sensor, temp) in snap.temperatures {
                        global.temperatures.insert(format!("{}/{}", dev_name, sensor), temp);
                    }
                    for (fan, rpm) in snap.fan_rpms {
                        global.fan_rpms.insert(format!("{}/{}", dev_name, fan), rpm);
                    }
                }
            }
            global
        };

        // Helper to format regulator state for AppState
        let format_regulator_state = |r: &Regulator,
                                      global_snap: &crate::cooler::DeviceSnapshot,
                                      engine_status: String|
         -> RegulatorState {
            let mut all_temps = HashMap::new();
            for sensor in &r.sensors {
                if let Some(&temp) = global_snap.temperatures.get(sensor) {
                    all_temps.insert(sensor.clone(), temp);
                }
            }
            let status_text = format_loop_status(r, global_snap, &engine_status);
            RegulatorState {
                name: r.name.clone(),
                device_name: "Grid".to_string(),
                target: r.engine.target_temp(),
                temp_history: r.temp_history.clone(),
                fan_history: r.fan_history.clone(),
                status_text,
                all_temperatures: all_temps,
            }
        };

        // Broadcast initial state
        let global_snap = get_global_snapshot(&devices);
        let mut current_app_state = AppState {
            regulators: regulators
                .iter()
                .map(|r| format_regulator_state(r, &global_snap, "Initializing".to_string()))
                .collect(),
            global_snapshot: global_snap.clone(),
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
                    if let Some(reg) = regulators.iter_mut().find(|r| r.name == update.loop_name) {
                        reg.engine.set_target_temp(update.new_target_temp);
                        if let Some(state_reg) = current_app_state
                            .regulators
                            .iter_mut()
                            .find(|r| r.name == update.loop_name)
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
                            debug!(
                                "Client set target for loop {} to {:.2}°C",
                                regulator_idx, target
                            );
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

            if last_tick.elapsed() >= tick_rate {
                let elapsed = last_tick.elapsed();
                last_tick = Instant::now();

                debug!("Control loop tick: elapsed={:?}", elapsed);

                // 1. Read: Get global snapshot
                let global_snap = get_global_snapshot(&devices);

                // 2. Evaluate and collect writes
                let mut consolidated_duties: HashMap<
                    String,
                    HashMap<String, crate::cooler::FanDuty>,
                > = HashMap::new();
                let mut regulator_statuses = Vec::new();

                for regulator in &mut regulators {
                    let step = regulator.tick(&global_snap, elapsed);
                    regulator_statuses.push(step.status_message.clone());

                    for fan_target in &regulator.fan_targets {
                        if let Some((dev_name, fan_label)) = split_fully_qualified(fan_target) {
                            consolidated_duties
                                .entry(dev_name.to_string())
                                .or_default()
                                .insert(fan_label.to_string(), step.duty);
                        }
                    }
                }

                // 3. Write: Dispatch duties to devices
                for (dev_name, duties) in consolidated_duties {
                    if let Some(dev) = devices.get(&dev_name)
                        && let Err(err) = dev.lock().unwrap().apply_duties(&duties)
                    {
                        error!("Failed to write duties to {}: {}", dev_name, err);
                    }
                }

                // 4. Update AppState
                current_app_state = AppState {
                    regulators: regulators
                        .iter()
                        .enumerate()
                        .map(|(idx, r)| {
                            format_regulator_state(r, &global_snap, regulator_statuses[idx].clone())
                        })
                        .collect(),
                    global_snapshot: global_snap.clone(),
                };

                {
                    let mut lock = shared_state.write().unwrap();
                    *lock = Some(current_app_state.clone());
                }

                for reg in &current_app_state.regulators {
                    debug!(
                        "{}: Target={:.1}°C | {}",
                        reg.name, reg.target, reg.status_text
                    );
                }

                state_changed = true;
            }

            if state_changed {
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

fn format_loop_status(
    r: &Regulator,
    global_snap: &crate::cooler::DeviceSnapshot,
    engine_status: &str,
) -> String {
    let mut lines = Vec::new();
    lines.push(engine_status.to_string());
    lines.push("".to_string());

    let associated_devices = get_associated_devices(r);

    for dev in associated_devices {
        lines.push(format!("[{}]", dev));

        let prefix = format!("{}/", dev);

        // Collect and sort temps for this device
        let mut dev_temps = Vec::new();
        for (k, &v) in &global_snap.temperatures {
            if let Some(label) = k.strip_prefix(&prefix) {
                dev_temps.push((label, v));
            }
        }
        dev_temps.sort_by_key(|x| x.0);

        if !dev_temps.is_empty() {
            lines.push("  Temps:".to_string());
            let max_temp_len = dev_temps.iter().map(|x| x.0.len()).max().unwrap_or(0);
            let val_strs: Vec<String> = dev_temps.iter().map(|x| format!("{:.1}°C", x.1)).collect();
            let max_val_len = val_strs.iter().map(|s| s.len()).max().unwrap_or(0);
            for (idx, (label, _)) in dev_temps.iter().enumerate() {
                let pad = " ".repeat(max_temp_len - label.len() + 1);
                lines.push(format!(
                    "    {}:{}{:>width$}",
                    label,
                    pad,
                    val_strs[idx],
                    width = max_val_len
                ));
            }
        }

        // Collect and sort fans for this device
        let mut dev_fans = Vec::new();
        for (k, &v) in &global_snap.fan_rpms {
            if let Some(label) = k.strip_prefix(&prefix) {
                dev_fans.push((label, v));
            }
        }
        dev_fans.sort_by_key(|x| x.0);

        if !dev_fans.is_empty() {
            lines.push("  Fans:".to_string());
            let max_fan_len = dev_fans.iter().map(|x| x.0.len()).max().unwrap_or(0);
            let val_strs: Vec<String> = dev_fans.iter().map(|x| format!("{} RPM", x.1)).collect();
            let max_val_len = val_strs.iter().map(|s| s.len()).max().unwrap_or(0);
            for (idx, (label, _)) in dev_fans.iter().enumerate() {
                let pad = " ".repeat(max_fan_len - label.len() + 1);
                lines.push(format!(
                    "    {}:{}{:>width$}",
                    label,
                    pad,
                    val_strs[idx],
                    width = max_val_len
                ));
            }
        }
        lines.push("".to_string());
    }

    lines.join("\n")
}

fn get_associated_devices(r: &Regulator) -> Vec<String> {
    let mut devices = std::collections::HashSet::new();
    for sensor in &r.sensors {
        if let Some((dev, _)) = split_fully_qualified(sensor) {
            devices.insert(dev.to_string());
        }
    }
    for fan in &r.fan_targets {
        if let Some((dev, _)) = split_fully_qualified(fan) {
            devices.insert(dev.to_string());
        }
    }
    let mut v: Vec<_> = devices.into_iter().collect();
    v.sort();
    v
}

fn split_fully_qualified(s: &str) -> Option<(&str, &str)> {
    let (dev, label) = s.split_once('/')?;
    Some((dev, label))
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::cooler::DeviceSnapshot;
    use crate::cooler::FanDuty;
    use crate::regulator::{RegulationStrategy, RegulatorConfig, SensorWeighting};

    #[test]
    fn test_regulator_with_qualified_snapshot() {
        let engine_config = RegulatorConfig {
            name: "Test Loop".to_string(),
            sensors: SensorWeighting::Single("Fake Device/Water Temp".to_string()),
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

        let spec = LoopSpec {
            name: "Test Loop".to_string(),
            sensors: vec!["Fake Device/Water Temp".to_string()],
            target_temp: 40.0,
            fans: vec!["Fake Device/Pump Speed".to_string()],
            engine_config,
        };

        let mut regulator = Regulator::from_spec(&spec);

        let mut global_snap = DeviceSnapshot::default();
        global_snap
            .temperatures
            .insert("Fake Device/Water Temp".to_string(), 45.0);
        global_snap
            .fan_rpms
            .insert("Fake Device/Pump Speed".to_string(), 1200);

        let step = regulator.tick(&global_snap, Duration::from_secs(5));

        assert_eq!(regulator.temp_history.last().unwrap().1, 45.0);
        assert!(step.duty.value() > 20);
    }
}
