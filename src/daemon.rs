use crate::config::{ConfigReloadEvent, InitialConfig, LoopSpec};
use crate::cooler::{CoolingDevice, DeviceSnapshot, FanDuty, split_qualified_name};
use crate::error::{BuccaneerError, BuccaneerResult};
use crate::ipc::{
    AppState, ClientMessage, RegulatorState, bind_socket, receive_message, serialize_message,
    write_frame,
};
use crate::regulator::{RegulationStep, ThermalRegulator};
use crate::telemetry::MetricsServer;
use log::{debug, error, info, warn};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

const MAX_HISTORY_SAMPLES: usize = 90;
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_millis(200);

/// Borrowed mirror of `ServerMessage::StateSnapshot` so broadcasts serialize without cloning `AppState`.
#[derive(Serialize)]
enum ServerMessageRef<'a> {
    StateSnapshot(&'a AppState),
}

enum DaemonEvent {
    Reload(ConfigReloadEvent),
    ClientCommand { client_id: u64, msg: ClientMessage },
}

/// Manages a single decoupled thermal regulation loop on the backend.
pub struct CoolingLoop {
    pub name: String,
    pub engine: ThermalRegulator,
    pub temp_history: Vec<(f64, f64)>,
    pub fan_history: Vec<u64>,
    pub fan_targets: Vec<String>,
    pub sensors: Vec<String>,
}

impl CoolingLoop {
    /// Creates a new `CoolingLoop` from a validated `LoopSpec`.
    pub fn from_spec(spec: &LoopSpec) -> BuccaneerResult<Self> {
        let engine = ThermalRegulator::new(spec.engine_config.clone())?;
        Ok(Self {
            name: spec.name.clone(),
            engine,
            temp_history: Vec::with_capacity(MAX_HISTORY_SAMPLES),
            fan_history: Vec::with_capacity(MAX_HISTORY_SAMPLES),
            fan_targets: spec.fans.clone(),
            sensors: spec.sensors.clone(),
        })
    }

    /// Evaluates the loop using the global snapshot, updates historical buffers, and returns the step.
    pub fn tick(&mut self, global_snapshot: &DeviceSnapshot, elapsed: Duration) -> RegulationStep {
        let last_time = self.temp_history.last().map_or(0.0, |&(t, _)| t);

        let step = self.engine.step(global_snapshot, elapsed);
        let fan_duty = step.duty.value();

        if self.temp_history.len() >= MAX_HISTORY_SAMPLES {
            self.temp_history.remove(0);
            self.fan_history.remove(0);
        }

        let temp_val = step.effective_temp.unwrap_or(0.0);
        self.temp_history.push((
            last_time + 1000.0 * elapsed.as_secs_f64(),
            f64::from(temp_val),
        ));
        self.fan_history.push(u64::from(fan_duty));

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
    ) -> BuccaneerResult<()> {
        let mut devices: HashMap<String, Box<dyn CoolingDevice>> = HashMap::new();
        for dev_spec in initial_config.devices {
            match dev_spec.open_device() {
                Ok(dev) => {
                    devices.insert(dev_spec.name, dev);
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

        let mut cooling_loops: Vec<CoolingLoop> = initial_config
            .loops
            .iter()
            .map(CoolingLoop::from_spec)
            .collect::<BuccaneerResult<Vec<_>>>()?;

        let shared_state: Arc<RwLock<Option<AppState>>> = Arc::new(RwLock::new(None));

        let _metrics_server = if initial_config.metrics_enabled {
            Some(MetricsServer::start(
                initial_config.metrics_port,
                shared_state.clone(),
            )?)
        } else {
            None
        };

        let listener = bind_socket(socket_path)?;
        let clients: Arc<Mutex<Vec<(u64, UnixStream)>>> = Arc::new(Mutex::new(Vec::new()));
        let (event_tx, event_rx) = mpsc::channel();

        // Forward config reload events into the unified daemon event channel.
        let reload_tx = event_tx.clone();
        thread::spawn(move || {
            while let Ok(event) = reload_rx.recv() {
                if reload_tx.send(DaemonEvent::Reload(event)).is_err() {
                    break;
                }
            }
        });

        // Accept UNIX socket client connections.
        let clients_clone = clients.clone();
        let shared_state_clone = shared_state.clone();
        thread::spawn(move || {
            let mut next_client_id: u64 = 1;
            for stream_res in listener.incoming() {
                match stream_res {
                    Ok(mut stream) => {
                        let client_id = next_client_id;
                        next_client_id = next_client_id.wrapping_add(1);
                        info!("New client {} connected to UNIX socket", client_id);
                        let _ = stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));

                        // Push the latest state immediately before registering for broadcasts.
                        let initial_frame = {
                            let lock = shared_state_clone.read().unwrap_or_else(|e| e.into_inner());
                            lock.as_ref().and_then(|state| {
                                serialize_message(&ServerMessageRef::StateSnapshot(state)).ok()
                            })
                        };
                        if let Some(frame) = initial_frame
                            && write_frame(&mut stream, frame.as_bytes()).is_err()
                        {
                            continue;
                        }

                        match stream.try_clone() {
                            Ok(stream_clone) => {
                                clients_clone
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push((client_id, stream_clone));
                            }
                            Err(e) => {
                                warn!("Failed to clone client {} socket: {}", client_id, e);
                                continue;
                            }
                        }

                        let tx = event_tx.clone();
                        thread::spawn(move || {
                            let mut reader = BufReader::new(stream);
                            while let Ok(Some(msg)) =
                                receive_message::<_, ClientMessage>(&mut reader)
                            {
                                if tx
                                    .send(DaemonEvent::ClientCommand { client_id, msg })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            info!("Client {} disconnected", client_id);
                        });
                    }
                    Err(e) => {
                        warn!("Error accepting client connection: {}", e);
                    }
                }
            }
        });

        let mut tick_rate = initial_config.tick_rate;
        let mut last_tick = Instant::now();

        let global_snap = collect_global_snapshot(&mut devices);
        let mut current_app_state = AppState {
            regulators: cooling_loops
                .iter()
                .map(|r| build_regulator_state(r, &global_snap, "Initializing"))
                .collect(),
            global_snapshot: global_snap,
        };
        store_shared_state(&shared_state, &current_app_state);
        debug!(
            "Initial state initialized with {} cooling loops",
            current_app_state.regulators.len()
        );

        loop {
            let mut state_changed = false;
            let mut direct_replies: Vec<u64> = Vec::new();

            let remaining = tick_rate.saturating_sub(last_tick.elapsed());
            match event_rx.recv_timeout(remaining) {
                Ok(first_event) => {
                    if handle_event(
                        first_event,
                        &mut tick_rate,
                        &mut cooling_loops,
                        &mut current_app_state,
                        &mut state_changed,
                        &mut direct_replies,
                    ) {
                        return Ok(());
                    }
                    while let Ok(ev) = event_rx.try_recv() {
                        if handle_event(
                            ev,
                            &mut tick_rate,
                            &mut cooling_loops,
                            &mut current_app_state,
                            &mut state_changed,
                            &mut direct_replies,
                        ) {
                            return Ok(());
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    warn!("Daemon event channel closed unexpectedly");
                    return Ok(());
                }
            }

            let now = Instant::now();
            let elapsed = now.duration_since(last_tick);
            if elapsed >= tick_rate {
                last_tick = now;
                debug!("Control loop tick: elapsed={:?}", elapsed);

                // 1. Read: Poll all devices in parallel to build global snapshot.
                let global_snap = collect_global_snapshot(&mut devices);

                // 2. Evaluate loops and consolidate conflicting fan targets by highest duty.
                let mut consolidated_duties: HashMap<String, HashMap<String, FanDuty>> =
                    HashMap::new();
                let mut loop_statuses = Vec::with_capacity(cooling_loops.len());

                for cooling_loop in &mut cooling_loops {
                    let step = cooling_loop.tick(&global_snap, elapsed);
                    record_loop_duties(
                        &mut consolidated_duties,
                        &cooling_loop.fan_targets,
                        step.duty,
                    );
                    loop_statuses.push(step.status_message);
                }

                // 3. Write: Dispatch one consolidated duty batch per device.
                for (dev_name, duties) in consolidated_duties {
                    if let Some(dev) = devices.get_mut(&dev_name)
                        && let Err(err) = dev.apply_duties(&duties)
                    {
                        error!("Failed to write duties to {}: {}", dev_name, err);
                    }
                }

                // 4. Refresh shared AppState for Prometheus and IPC clients.
                current_app_state = AppState {
                    regulators: cooling_loops
                        .iter()
                        .zip(loop_statuses.iter())
                        .map(|(r, status)| build_regulator_state(r, &global_snap, status))
                        .collect(),
                    global_snapshot: global_snap,
                };

                for reg in &current_app_state.regulators {
                    debug!(
                        "{}: Target={:.1}°C | {}",
                        reg.name, reg.target, reg.status_text
                    );
                }

                state_changed = true;
            }

            if state_changed {
                store_shared_state(&shared_state, &current_app_state);
                broadcast_state(&clients, &current_app_state, None);
            } else if !direct_replies.is_empty() {
                broadcast_state(&clients, &current_app_state, Some(&direct_replies));
            }
        }
    }
}

/// Processes a single daemon event. Returns `true` when shutdown is requested.
fn handle_event(
    event: DaemonEvent,
    tick_rate: &mut Duration,
    cooling_loops: &mut [CoolingLoop],
    current_app_state: &mut AppState,
    state_changed: &mut bool,
    direct_replies: &mut Vec<u64>,
) -> bool {
    match event {
        DaemonEvent::Reload(reload) => {
            info!("Applying validated config reload event");
            *tick_rate = reload.tick_rate;
            for update in &reload.updated_setpoints {
                if let Some((idx, cooling_loop)) = cooling_loops
                    .iter_mut()
                    .enumerate()
                    .find(|(_, r)| r.name == update.loop_name)
                {
                    cooling_loop.engine.set_target_temp(update.new_target_temp);
                    let applied = cooling_loop.engine.target_temp();
                    if let Some(state_reg) = current_app_state.regulators.get_mut(idx) {
                        state_reg.target = applied;
                    }
                    info!(
                        "Updated setpoint for {}: {:.2}°C",
                        cooling_loop.name, applied
                    );
                }
            }
            *state_changed = true;
        }
        DaemonEvent::ClientCommand { client_id, msg } => match msg {
            ClientMessage::SetTarget {
                regulator_idx,
                target,
            } => {
                if !target.is_finite() {
                    warn!("Ignoring non-finite SetTarget from client {}", client_id);
                    return false;
                }
                if let Some(cooling_loop) = cooling_loops.get_mut(regulator_idx) {
                    cooling_loop.engine.set_target_temp(target);
                    let applied = cooling_loop.engine.target_temp();
                    if let Some(state_reg) = current_app_state.regulators.get_mut(regulator_idx) {
                        state_reg.target = applied;
                    }
                    *state_changed = true;
                    debug!(
                        "Client {} set target for loop {} to {:.2}°C",
                        client_id, regulator_idx, applied
                    );
                }
            }
            ClientMessage::GetState => {
                if !direct_replies.contains(&client_id) {
                    direct_replies.push(client_id);
                }
            }
            ClientMessage::Quit => {
                info!(
                    "Received Quit command from client {}. Shutting down daemon.",
                    client_id
                );
                return true;
            }
        },
    }
    false
}

/// Polls all devices in parallel using scoped threads and prefixes channel keys with device names.
fn collect_global_snapshot(
    devices: &mut HashMap<String, Box<dyn CoolingDevice>>,
) -> DeviceSnapshot {
    let mut global = DeviceSnapshot::default();
    if devices.len() <= 1 {
        for (dev_name, dev) in devices.iter_mut() {
            match dev.read_snapshot() {
                Ok(snap) => merge_device_snapshot(&mut global, dev_name, snap),
                Err(err) => warn!("Failed to read snapshot from '{}': {}", dev_name, err),
            }
        }
        return global;
    }

    let results: Vec<(&str, BuccaneerResult<DeviceSnapshot>)> = thread::scope(|scope| {
        let handles: Vec<_> = devices
            .iter_mut()
            .map(|(dev_name, dev)| {
                let name = dev_name.as_str();
                scope.spawn(move || (name, dev.read_snapshot()))
            })
            .collect();

        handles
            .into_iter()
            .filter_map(|handle| match handle.join() {
                Ok(res) => Some(res),
                Err(_) => {
                    error!("Device polling thread panicked");
                    None
                }
            })
            .collect()
    });

    for (dev_name, res) in results {
        match res {
            Ok(snap) => merge_device_snapshot(&mut global, dev_name, snap),
            Err(err) => warn!("Failed to read snapshot from '{}': {}", dev_name, err),
        }
    }
    global
}

fn merge_device_snapshot(global: &mut DeviceSnapshot, dev_name: &str, snap: DeviceSnapshot) {
    for (sensor, temp) in snap.temperatures {
        global
            .temperatures
            .insert(format!("{dev_name}/{sensor}"), temp);
    }
    for (fan, rpm) in snap.fan_rpms {
        global.fan_rpms.insert(format!("{dev_name}/{fan}"), rpm);
    }
}

/// Records commanded duty for each `"Device/Fan"` target, resolving conflicts by keeping the highest duty.
fn record_loop_duties(
    consolidated: &mut HashMap<String, HashMap<String, FanDuty>>,
    fan_targets: &[String],
    duty: FanDuty,
) {
    for fan_target in fan_targets {
        if let Some((dev_name, fan_label)) = split_qualified_name(fan_target) {
            consolidated
                .entry(dev_name.to_string())
                .or_default()
                .entry(fan_label.to_string())
                .and_modify(|existing| *existing = (*existing).max(duty))
                .or_insert(duty);
        }
    }
}

fn store_shared_state(shared: &RwLock<Option<AppState>>, state: &AppState) {
    let mut lock = shared.write().unwrap_or_else(|e| e.into_inner());
    *lock = Some(state.clone());
}

fn broadcast_state(
    clients: &Mutex<Vec<(u64, UnixStream)>>,
    state: &AppState,
    only_clients: Option<&[u64]>,
) {
    let frame = match serialize_message(&ServerMessageRef::StateSnapshot(state)) {
        Ok(json) => json,
        Err(err) => {
            error!("Failed to serialize AppState snapshot: {}", err);
            return;
        }
    };
    let bytes = frame.as_bytes();
    let mut clients_lock = clients.lock().unwrap_or_else(|e| e.into_inner());
    clients_lock.retain_mut(|(id, stream)| {
        if let Some(targets) = only_clients
            && !targets.contains(id)
        {
            return true;
        }
        write_frame(stream, bytes).is_ok()
    });
}

fn build_regulator_state(
    r: &CoolingLoop,
    global_snap: &DeviceSnapshot,
    engine_status: &str,
) -> RegulatorState {
    RegulatorState {
        name: r.name.clone(),
        target: r.engine.target_temp(),
        temp_history: r.temp_history.clone(),
        fan_history: r.fan_history.clone(),
        status_text: format_loop_status(r, global_snap, engine_status),
    }
}

fn format_loop_status(
    r: &CoolingLoop,
    global_snap: &DeviceSnapshot,
    engine_status: &str,
) -> String {
    let mut lines = vec![engine_status.to_string(), String::new()];

    for dev in associated_devices(r) {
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
    let max_label = rows.iter().map(|(l, _)| l.len()).max().unwrap_or(0);
    let max_val = rows.iter().map(|(_, v)| v.len()).max().unwrap_or(0);
    for (label, val) in rows {
        let gap = max_label - label.len() + 1;
        lines.push(format!("    {label}:{:gap$}{val:>max_val$}", ""));
    }
}

fn associated_devices(r: &CoolingLoop) -> BTreeSet<&str> {
    r.sensors
        .iter()
        .chain(r.fan_targets.iter())
        .filter_map(|addr| split_qualified_name(addr).map(|(dev, _)| dev))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cooler::FakeCoolingDevice;
    use crate::ipc::ServerMessage;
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

        let mut cooling_loop = CoolingLoop::from_spec(&spec).unwrap();

        let mut global_snap = DeviceSnapshot::default();
        global_snap
            .temperatures
            .insert("Fake Device/Water Temp".to_string(), 45.0);
        global_snap
            .fan_rpms
            .insert("Fake Device/Pump Speed".to_string(), 1200);

        let step = cooling_loop.tick(&global_snap, Duration::from_secs(5));

        assert_eq!(cooling_loop.temp_history.last().unwrap().1, 45.0);
        assert!(step.duty.value() > 20);
    }

    #[test]
    fn test_conflicting_fan_duties_pick_highest() {
        let mut consolidated = HashMap::new();
        let shared = vec!["Cmdr/Rad 1".to_string()];

        record_loop_duties(&mut consolidated, &shared, FanDuty::new(75).unwrap());
        record_loop_duties(&mut consolidated, &shared, FanDuty::new(40).unwrap());
        assert_eq!(consolidated["Cmdr"]["Rad 1"].value(), 75);

        record_loop_duties(&mut consolidated, &shared, FanDuty::new(90).unwrap());
        assert_eq!(consolidated["Cmdr"]["Rad 1"].value(), 90);
    }

    #[test]
    fn test_parallel_global_snapshot_collection() {
        let dev_a = FakeCoolingDevice::new(DeviceSnapshot {
            temperatures: HashMap::from([("Temp A".to_string(), 32.5)]),
            fan_rpms: HashMap::from([("Fan A".to_string(), 900)]),
        });
        let dev_b = FakeCoolingDevice::new(DeviceSnapshot {
            temperatures: HashMap::from([("Temp B".to_string(), 41.0)]),
            fan_rpms: HashMap::from([("Fan B".to_string(), 1500)]),
        });

        let mut devices: HashMap<String, Box<dyn CoolingDevice>> = HashMap::new();
        devices.insert("Alpha".to_string(), Box::new(dev_a));
        devices.insert("Beta".to_string(), Box::new(dev_b));

        let snap = collect_global_snapshot(&mut devices);
        assert_eq!(snap.temperatures.get("Alpha/Temp A"), Some(&32.5));
        assert_eq!(snap.temperatures.get("Beta/Temp B"), Some(&41.0));
        assert_eq!(snap.fan_rpms.get("Alpha/Fan A"), Some(&900));
        assert_eq!(snap.fan_rpms.get("Beta/Fan B"), Some(&1500));
    }

    #[test]
    fn test_server_message_ref_matches_owned_serialization() {
        let state = AppState {
            regulators: vec![RegulatorState {
                name: "Loop".to_string(),
                target: 40.0,
                temp_history: vec![(0.0, 39.0)],
                fan_history: vec![30],
                status_text: "OK".to_string(),
            }],
            global_snapshot: DeviceSnapshot::default(),
        };
        let borrowed = serialize_message(&ServerMessageRef::StateSnapshot(&state)).unwrap();
        let owned = serialize_message(&ServerMessage::StateSnapshot(state)).unwrap();
        assert_eq!(borrowed, owned);
    }
}
