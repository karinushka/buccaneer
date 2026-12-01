use crate::commander_core::{CommanderCore, MockCommanderCoreDevice};
use crate::commander_pro::{CommanderPro, MockCommanderDevice};
use crate::cooler::{CoolingDevice, FanDuty, open_device};
use crate::error::{BuccaneerError, BuccaneerResult};
use crate::hydro_platinum::{HydroPlatinum, MockHydroDevice};
use crate::regulator::{RegulationStrategy, RegulatorConfig, SensorWeighting, ThermalRegulator};
use log::warn;
use notify::{Event, EventKind, RecursiveMode, Watcher};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_DELTA_SECS: u8 = 5;
const DEFAULT_TARGET_TEMP: f32 = 42.0;
const DEFAULT_METRICS_PORT: u16 = 9940;
const DEFAULT_SPEED_FLOOR: u8 = 20;
const DEFAULT_FAIL_SAFE_DUTY: u8 = 100;
const DEFAULT_KP: f32 = 8.0;
const DEFAULT_KI: f32 = 0.4;
const DEFAULT_KD: f32 = 4.0;
const DEFAULT_MAX_INTEGRAL: f32 = 200.0;
const DEFAULT_SENSOR_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_MAX_TICK_DELTA: Duration = Duration::from_secs(30);
const RELOAD_DEBOUNCE: Duration = Duration::from_millis(100);

// --- Private TOML Deserialization Structs (Hidden behind the seam) ---

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct TomlConfig {
    delta: Option<u8>,
    target: Option<f32>,
    #[serde(default)]
    devices: Vec<TomlDeviceConfig>,
    #[serde(default)]
    loops: Vec<TomlLoopConfig>,
    #[serde(default)]
    metrics: TomlMetricsConfig,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct TomlMetricsConfig {
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_port")]
    port: u16,
}

impl Default for TomlMetricsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port: DEFAULT_METRICS_PORT,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_port() -> u16 {
    DEFAULT_METRICS_PORT
}

#[derive(Debug, Deserialize, Clone)]
#[serde(tag = "type", deny_unknown_fields)]
enum TomlDeviceConfig {
    HydroPlatinum {
        name: String,
        #[serde(default)]
        temp_labels: HashMap<String, String>,
        #[serde(default)]
        fan_labels: HashMap<String, String>,
    },
    CommanderPro {
        name: String,
        #[serde(default)]
        temp_labels: HashMap<String, String>,
        #[serde(default)]
        fan_labels: HashMap<String, String>,
    },
    CommanderCore {
        name: String,
        #[serde(default)]
        has_pump: Option<bool>,
        #[serde(default)]
        temp_labels: HashMap<String, String>,
        #[serde(default)]
        fan_labels: HashMap<String, String>,
    },
    MockHydro {
        name: String,
        temp: u16,
        change_high: u8,
        change_low: u8,
        #[serde(default)]
        temp_labels: HashMap<String, String>,
        #[serde(default)]
        fan_labels: HashMap<String, String>,
    },
    MockCommander {
        name: String,
        temp: u16,
        change_high: u8,
        change_low: u8,
        #[serde(default)]
        temp_labels: HashMap<String, String>,
        #[serde(default)]
        fan_labels: HashMap<String, String>,
    },
    MockCommanderCore {
        name: String,
        #[serde(default)]
        has_pump: Option<bool>,
        temp: u16,
        change_high: u8,
        change_low: u8,
        #[serde(default)]
        temp_labels: HashMap<String, String>,
        #[serde(default)]
        fan_labels: HashMap<String, String>,
    },
}

impl TomlDeviceConfig {
    fn name(&self) -> &str {
        match self {
            Self::HydroPlatinum { name, .. }
            | Self::CommanderPro { name, .. }
            | Self::CommanderCore { name, .. }
            | Self::MockHydro { name, .. }
            | Self::MockCommander { name, .. }
            | Self::MockCommanderCore { name, .. } => name,
        }
    }

    fn is_physical(&self) -> bool {
        matches!(
            self,
            Self::HydroPlatinum { .. } | Self::CommanderPro { .. } | Self::CommanderCore { .. }
        )
    }

    fn into_device_spec(self) -> DeviceSpec {
        match self {
            Self::HydroPlatinum {
                name,
                temp_labels,
                fan_labels,
            } => {
                let open_name = name.clone();
                DeviceSpec::new(name, move || {
                    let dev = open_device(&open_name)?;
                    let hydro = HydroPlatinum::new(dev, temp_labels.clone(), fan_labels.clone())?;
                    Ok(Arc::new(Mutex::new(hydro)))
                })
            }
            Self::CommanderPro {
                name,
                temp_labels,
                fan_labels,
            } => {
                let open_name = name.clone();
                DeviceSpec::new(name, move || {
                    let dev = open_device(&open_name)?;
                    let commander =
                        CommanderPro::new(dev, temp_labels.clone(), fan_labels.clone())?;
                    Ok(Arc::new(Mutex::new(commander)))
                })
            }
            Self::CommanderCore {
                name,
                has_pump,
                temp_labels,
                fan_labels,
            } => {
                let open_name = name.clone();
                DeviceSpec::new(name, move || {
                    let dev = open_device(&open_name)?;
                    let commander = CommanderCore::new(
                        dev,
                        &open_name,
                        has_pump,
                        temp_labels.clone(),
                        fan_labels.clone(),
                    )?;
                    Ok(Arc::new(Mutex::new(commander)))
                })
            }
            Self::MockHydro {
                name,
                temp,
                change_high,
                change_low,
                temp_labels,
                fan_labels,
            } => DeviceSpec::new(name, move || {
                let mock_dev = MockHydroDevice::new(temp, change_high, change_low);
                let hydro = HydroPlatinum::new(mock_dev, temp_labels.clone(), fan_labels.clone())?;
                Ok(Arc::new(Mutex::new(hydro)))
            }),
            Self::MockCommander {
                name,
                temp,
                change_high,
                change_low,
                temp_labels,
                fan_labels,
            } => DeviceSpec::new(name, move || {
                let mock_dev = MockCommanderDevice::new(temp, change_high, change_low);
                let commander =
                    CommanderPro::new(mock_dev, temp_labels.clone(), fan_labels.clone())?;
                Ok(Arc::new(Mutex::new(commander)))
            }),
            Self::MockCommanderCore {
                name,
                has_pump,
                temp,
                change_high,
                change_low,
                temp_labels,
                fan_labels,
            } => {
                let dev_name = name.clone();
                DeviceSpec::new(name, move || {
                    let mock_dev = MockCommanderCoreDevice::new(temp, change_high, change_low);
                    let commander = CommanderCore::new(
                        mock_dev,
                        &dev_name,
                        has_pump,
                        temp_labels.clone(),
                        fan_labels.clone(),
                    )?;
                    Ok(Arc::new(Mutex::new(commander)))
                })
            }
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct TomlLoopConfig {
    name: String,
    target: Option<f32>,
    sensors: Vec<String>,
    fans: Vec<String>,
    speed_floor: Option<u8>,
    fail_safe_duty: Option<u8>,
    kp: Option<f32>,
    ki: Option<f32>,
    kd: Option<f32>,
    max_integral: Option<f32>,
}

// --- Public Domain Specifications (The Seam) ---

/// CLI overrides passed once at startup that permanently overlay TOML settings.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CliOverrides {
    pub target_temp: Option<f32>,
    pub delta_secs: Option<u8>,
    pub mock_mode: bool,
}

type DeviceFactory = Arc<dyn Fn() -> BuccaneerResult<Arc<Mutex<dyn CoolingDevice>>> + Send + Sync>;

/// Specification for initializing a physical or mock cooling device.
#[derive(Clone)]
pub struct DeviceSpec {
    pub name: String,
    device_factory: DeviceFactory,
}

impl fmt::Debug for DeviceSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceSpec")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl DeviceSpec {
    fn new<F>(name: String, factory: F) -> Self
    where
        F: Fn() -> BuccaneerResult<Arc<Mutex<dyn CoolingDevice>>> + Send + Sync + 'static,
    {
        Self {
            name,
            device_factory: Arc::new(factory),
        }
    }

    /// Instantiates the concrete hardware adapter.
    pub fn open_device(&self) -> BuccaneerResult<Arc<Mutex<dyn CoolingDevice>>> {
        (self.device_factory)()
    }
}

/// Specification for a decoupled thermal regulation loop.
#[derive(Debug, Clone, PartialEq)]
pub struct LoopSpec {
    pub name: String,
    pub sensors: Vec<String>, // Fully-qualified names, e.g., ["Front Commander/Coolant Temp"]
    pub target_temp: f32,
    pub fans: Vec<String>, // Fully-qualified names, e.g., ["Front Commander/Radiator Fan"]
    pub engine_config: RegulatorConfig,
}

/// The authoritative initial domain configuration returned at startup.
#[derive(Debug, Clone)]
pub struct InitialConfig {
    pub devices: Vec<DeviceSpec>,
    pub loops: Vec<LoopSpec>,
    pub tick_rate: Duration,
    pub metrics_enabled: bool,
    pub metrics_port: u16,
}

/// Domain event emitted across the in-process seam when on-disk configuration is modified and re-validated.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigReloadEvent {
    pub tick_rate: Duration,
    pub updated_setpoints: Vec<LoopSetpointUpdate>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoopSetpointUpdate {
    pub loop_name: String,
    pub new_target_temp: f32,
}

/// An autonomous domain module managing configuration loading, override merging, and live filesystem reloading.
pub struct ConfigManager;

impl ConfigManager {
    /// Loads, validates, and merges CLI overrides without spawning background watch threads.
    pub fn load_only<P: AsRef<Path>>(
        path: P,
        overrides: CliOverrides,
    ) -> BuccaneerResult<InitialConfig> {
        let content = fs::read_to_string(&path)?;
        Self::parse_and_validate(&content, &overrides)
    }

    pub fn load_and_watch<P: AsRef<Path>>(
        path: P,
        overrides: CliOverrides,
    ) -> BuccaneerResult<(InitialConfig, Receiver<ConfigReloadEvent>)> {
        let initial = Self::load_only(&path, overrides.clone())?;
        let path_buf = path.as_ref().to_path_buf();
        let (tx, rx) = mpsc::channel();
        let (watch_tx, watch_rx) = mpsc::channel();

        let mut watcher = notify::recommended_watcher(move |res| {
            let _ = watch_tx.send(res);
        })
        .map_err(|e| {
            BuccaneerError::Config(format!("Failed to create filesystem watcher: {}", e))
        })?;

        let watch_target = match path_buf.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };

        watcher
            .watch(watch_target, RecursiveMode::NonRecursive)
            .map_err(|e| {
                BuccaneerError::Config(format!(
                    "Failed to watch directory {:?}: {}",
                    watch_target, e
                ))
            })?;

        thread::spawn(move || {
            let _watcher = watcher;
            while let Ok(res) = watch_rx.recv() {
                let matched = match res {
                    Ok(event) => is_matching_change(&event, &path_buf),
                    Err(e) => {
                        warn!("Watch error: {}", e);
                        false
                    }
                };
                if !matched {
                    continue;
                }

                // Coalesce bursts of editor/atomic-save events until the debounce window is quiet.
                let mut deadline = Instant::now() + RELOAD_DEBOUNCE;
                while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                    match watch_rx.recv_timeout(remaining) {
                        Ok(Ok(ev)) if is_matching_change(&ev, &path_buf) => {
                            deadline = Instant::now() + RELOAD_DEBOUNCE;
                        }
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => warn!("Watch error: {}", e),
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }

                if let Some(reload_event) = read_reload_event(&path_buf, &overrides)
                    && tx.send(reload_event).is_err()
                {
                    return; // Receiver dropped
                }
            }
        });

        Ok((initial, rx))
    }

    /// Parses TOML content, validates domain invariants, merges CLI overrides, and synthesizes mock fallbacks.
    pub fn parse_and_validate(
        content: &str,
        overrides: &CliOverrides,
    ) -> BuccaneerResult<InitialConfig> {
        let toml_cfg: TomlConfig = toml::from_str(content)
            .map_err(|e| BuccaneerError::Config(format!("Failed to parse TOML config: {}", e)))?;

        let delta_val = overrides
            .delta_secs
            .or(toml_cfg.delta)
            .unwrap_or(DEFAULT_DELTA_SECS);
        if delta_val == 0 {
            return Err(BuccaneerError::Config(
                "delta must be at least 1 second".to_string(),
            ));
        }
        let tick_rate = Duration::from_secs(u64::from(delta_val));

        let global_target = overrides
            .target_temp
            .or(toml_cfg.target)
            .unwrap_or(DEFAULT_TARGET_TEMP);
        if !is_valid_target(global_target) {
            return Err(BuccaneerError::Config(
                "Target temperature must be between 0.0 and 100.0 °C".to_string(),
            ));
        }

        let mut declared_devices = HashSet::new();
        let mut devices = Vec::new();
        for dev_cfg in toml_cfg.devices {
            let name = dev_cfg.name();
            if name.is_empty() || name.contains('/') {
                return Err(BuccaneerError::Config(format!(
                    "Invalid device name '{}': must be non-empty and cannot contain '/'",
                    name
                )));
            }
            if !declared_devices.insert(name.to_string()) {
                return Err(BuccaneerError::Config(format!(
                    "Duplicate device name '{}'",
                    name
                )));
            }
            if overrides.mock_mode && dev_cfg.is_physical() {
                continue;
            }
            devices.push(dev_cfg.into_device_spec());
        }

        let mut seen_loops = HashSet::new();
        let mut loops = Vec::with_capacity(toml_cfg.loops.len());
        for loop_cfg in toml_cfg.loops {
            if loop_cfg.name.is_empty() {
                return Err(BuccaneerError::Config(
                    "Loop name cannot be empty".to_string(),
                ));
            }
            if !seen_loops.insert(loop_cfg.name.clone()) {
                return Err(BuccaneerError::Config(format!(
                    "Duplicate loop name '{}'",
                    loop_cfg.name
                )));
            }
            let spec = build_loop_spec(loop_cfg, global_target, overrides, &declared_devices)?;
            loops.push(spec);
        }

        // --- Mock Mode Fallbacks ---
        if overrides.mock_mode && devices.is_empty() {
            warn!(
                "Mock mode active but no mock devices in config. Synthesizing default mock hydro device and loop."
            );
            let (mock_dev, mock_loop) = synthesize_default_mock(global_target)?;
            devices.push(mock_dev);
            // Drop unbacked physical loops so they don't immediately enter fail-safe fallback.
            loops.clear();
            loops.push(mock_loop);
        }

        Ok(InitialConfig {
            devices,
            loops,
            tick_rate,
            metrics_enabled: toml_cfg.metrics.enabled,
            metrics_port: toml_cfg.metrics.port,
        })
    }
}

fn is_valid_target(target: f32) -> bool {
    target.is_finite() && (0.0..=100.0).contains(&target)
}

fn validate_channel_address(
    addr: &str,
    loop_name: &str,
    kind: &str,
    declared_devices: &HashSet<String>,
) -> BuccaneerResult<()> {
    let Some((dev, label)) = addr.split_once('/') else {
        return Err(BuccaneerError::Config(format!(
            "Invalid {} address '{}' in loop '{}': expected 'Device/Label'",
            kind, addr, loop_name
        )));
    };
    if dev.is_empty() || label.is_empty() {
        return Err(BuccaneerError::Config(format!(
            "Invalid {} address '{}' in loop '{}': device and label must be non-empty",
            kind, addr, loop_name
        )));
    }
    if !declared_devices.contains(dev) {
        return Err(BuccaneerError::Config(format!(
            "Loop '{}' references unknown device '{}' in {} '{}'",
            loop_name, dev, kind, addr
        )));
    }
    Ok(())
}

fn build_loop_spec(
    loop_cfg: TomlLoopConfig,
    global_target: f32,
    overrides: &CliOverrides,
    declared_devices: &HashSet<String>,
) -> BuccaneerResult<LoopSpec> {
    let target_val = overrides
        .target_temp
        .or(loop_cfg.target)
        .unwrap_or(global_target);
    if !is_valid_target(target_val) {
        return Err(BuccaneerError::Config(format!(
            "Invalid target temp for loop '{}': {}",
            loop_cfg.name, target_val
        )));
    }

    if loop_cfg.sensors.is_empty() {
        return Err(BuccaneerError::Config(format!(
            "Loop '{}' must have at least one sensor",
            loop_cfg.name
        )));
    }

    for sensor in &loop_cfg.sensors {
        validate_channel_address(sensor, &loop_cfg.name, "sensor", declared_devices)?;
    }
    for fan in &loop_cfg.fans {
        validate_channel_address(fan, &loop_cfg.name, "fan", declared_devices)?;
    }

    let sensor_weighting = if loop_cfg.sensors.len() == 1 {
        SensorWeighting::Single(loop_cfg.sensors[0].clone())
    } else {
        SensorWeighting::Max(loop_cfg.sensors.clone())
    };

    let speed_floor = FanDuty::new(loop_cfg.speed_floor.unwrap_or(DEFAULT_SPEED_FLOOR))?;
    let fail_safe_duty = FanDuty::new(loop_cfg.fail_safe_duty.unwrap_or(DEFAULT_FAIL_SAFE_DUTY))?;

    let engine_config = RegulatorConfig {
        name: loop_cfg.name.clone(),
        sensors: sensor_weighting,
        strategy: RegulationStrategy::Pid {
            kp: loop_cfg.kp.unwrap_or(DEFAULT_KP),
            ki: loop_cfg.ki.unwrap_or(DEFAULT_KI),
            kd: loop_cfg.kd.unwrap_or(DEFAULT_KD),
            setpoint: target_val,
            max_integral: loop_cfg.max_integral.unwrap_or(DEFAULT_MAX_INTEGRAL),
        },
        speed_floor,
        fail_safe_duty,
        sensor_timeout: DEFAULT_SENSOR_TIMEOUT,
        max_tick_delta: DEFAULT_MAX_TICK_DELTA,
        max_slew_rate_per_sec: None,
    };

    // Validate all regulator invariants up front so startup and live reloads reject bad configs.
    let _ = ThermalRegulator::new(engine_config.clone())?;

    Ok(LoopSpec {
        name: loop_cfg.name,
        sensors: loop_cfg.sensors,
        target_temp: target_val,
        fans: loop_cfg.fans,
        engine_config,
    })
}

fn synthesize_default_mock(target_val: f32) -> BuccaneerResult<(DeviceSpec, LoopSpec)> {
    let dev_name = "Default Mock Hydro".to_string();
    let dev_spec = DeviceSpec::new(dev_name.clone(), move || {
        let mock_dev = MockHydroDevice::new(4000, 50, 30);
        let hydro = HydroPlatinum::new(mock_dev, HashMap::new(), HashMap::new())?;
        Ok(Arc::new(Mutex::new(hydro)))
    });

    let loop_name = "Default Mock Loop".to_string();
    let sensors = vec![format!("{}/Liquid", dev_name)];
    let fans = vec![
        format!("{}/Top Fan", dev_name),
        format!("{}/Bottom Fan", dev_name),
        format!("{}/Pump", dev_name),
    ];
    let declared = HashSet::from([dev_name]);
    let loop_spec = build_loop_spec(
        TomlLoopConfig {
            name: loop_name,
            target: Some(target_val),
            sensors,
            fans,
            speed_floor: None,
            fail_safe_duty: None,
            kp: None,
            ki: None,
            kd: None,
            max_integral: None,
        },
        target_val,
        &CliOverrides::default(),
        &declared,
    )?;

    Ok((dev_spec, loop_spec))
}

fn is_matching_change(event: &Event, target: &Path) -> bool {
    if !matches!(event.kind, EventKind::Modify(_) | EventKind::Create(_)) {
        return false;
    }
    let canonical_target = target.canonicalize().ok();
    event.paths.iter().any(
        |p| match (p.canonicalize().ok(), canonical_target.as_ref()) {
            (Some(cp), Some(ct)) => &cp == ct,
            _ => p.file_name() == target.file_name(),
        },
    )
}

fn read_reload_event(path: &Path, overrides: &CliOverrides) -> Option<ConfigReloadEvent> {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(err) => {
            warn!(
                "Failed to read modified config file (error absorbed): {}",
                err
            );
            return None;
        }
    };

    match ConfigManager::parse_and_validate(&content, overrides) {
        Ok(new_config) => {
            let updated_setpoints = new_config
                .loops
                .into_iter()
                .map(|l| LoopSetpointUpdate {
                    loop_name: l.name,
                    new_target_temp: l.target_temp,
                })
                .collect();
            Some(ConfigReloadEvent {
                tick_rate: new_config.tick_rate,
                updated_setpoints,
            })
        }
        Err(err) => {
            warn!(
                "Config reload validation failed (error absorbed, keeping old config): {}",
                err
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::SystemTime;

    static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn create_temp_dir() -> (TempDirGuard, PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir_path = std::env::temp_dir().join(format!(
            "buccaneer_test_{}_{}_{}",
            std::process::id(),
            nanos,
            seq
        ));
        fs::create_dir_all(&dir_path).unwrap();
        (TempDirGuard(dir_path.clone()), dir_path)
    }

    #[test]
    fn test_checked_in_config_parses_with_loops() {
        let cfg = ConfigManager::load_only("buccaneer.toml", CliOverrides::default()).unwrap();
        assert_eq!(cfg.devices.len(), 2);
        assert_eq!(cfg.loops.len(), 3);
    }

    #[test]
    fn test_override_merging() {
        let (_guard, dir_path) = create_temp_dir();
        let config_path = dir_path.join("test_override.toml");
        let toml_content = r#"
            target = 35.0
            delta = 10
            [[devices]]
            type = "MockHydro"
            name = "TestHydro"
            temp = 4000
            change_high = 50
            change_low = 30

            [[loops]]
            name = "Test Loop"
            sensors = ["TestHydro/Liquid"]
            fans = ["TestHydro/Top Fan"]
        "#;
        fs::write(&config_path, toml_content).unwrap();

        let overrides = CliOverrides {
            target_temp: Some(50.0), // Should override 35.0
            delta_secs: Some(2),     // Should override 10
            mock_mode: true,
        };

        let initial = ConfigManager::load_only(&config_path, overrides).unwrap();
        assert_eq!(initial.tick_rate, Duration::from_secs(2));
        assert_eq!(initial.devices.len(), 1);
        assert_eq!(initial.loops.len(), 1);
        assert_eq!(initial.loops[0].target_temp, 50.0);
    }

    #[test]
    fn test_custom_pid_parameters_parsing() {
        let (_guard, dir_path) = create_temp_dir();
        let config_path = dir_path.join("test_custom_pid.toml");
        let toml_content = r#"
            target = 40.0
            [[devices]]
            type = "MockHydro"
            name = "TestHydro"
            temp = 4000
            change_high = 50
            change_low = 30

            [[loops]]
            name = "Test Loop"
            sensors = ["TestHydro/Liquid"]
            fans = ["TestHydro/Top Fan"]
            kp = 10.0
            ki = 0.5
            kd = 5.0
            max_integral = 150.0
        "#;
        fs::write(&config_path, toml_content).unwrap();

        let overrides = CliOverrides {
            target_temp: None,
            delta_secs: None,
            mock_mode: true,
        };

        let initial = ConfigManager::load_only(&config_path, overrides).unwrap();
        assert_eq!(initial.loops.len(), 1);
        let spec = &initial.loops[0];
        if let RegulationStrategy::Pid {
            kp,
            ki,
            kd,
            max_integral,
            ..
        } = spec.engine_config.strategy
        {
            assert_eq!(kp, 10.0);
            assert_eq!(ki, 0.5);
            assert_eq!(kd, 5.0);
            assert_eq!(max_integral, 150.0);
        } else {
            panic!("Expected PID strategy");
        }
    }

    #[test]
    fn test_mock_fallback_synthesis_drops_physical_loops() {
        let (_guard, dir_path) = create_temp_dir();
        let config_path = dir_path.join("test_mock_fallback.toml");
        let toml_content = r#"
            target = 40.0
            [[devices]]
            type = "HydroPlatinum"
            name = "PhysicalHydro"

            [[loops]]
            name = "Physical Loop"
            sensors = ["PhysicalHydro/Liquid"]
            fans = ["PhysicalHydro/Top Fan"]
        "#;
        fs::write(&config_path, toml_content).unwrap();

        let overrides = CliOverrides {
            target_temp: None,
            delta_secs: None,
            mock_mode: true,
        };

        let initial = ConfigManager::load_only(&config_path, overrides).unwrap();
        assert_eq!(initial.devices.len(), 1);
        assert_eq!(initial.devices[0].name, "Default Mock Hydro");
        assert_eq!(initial.loops.len(), 1);
        assert_eq!(initial.loops[0].name, "Default Mock Loop");

        assert!(initial.devices[0].open_device().is_ok());
    }

    #[test]
    fn test_rejects_invalid_config_fields_and_invariants() {
        let cases = [
            // Unknown field in device (legacy schema)
            r#"
                [[devices]]
                type = "MockHydro"
                name = "H"
                temp = 4000
                change_high = 50
                change_low = 30
                regulators = []
            "#,
            // Zero delta
            "delta = 0",
            // speed_floor > fail_safe_duty
            r#"
                [[devices]]
                type = "MockHydro"
                name = "H"
                temp = 4000
                change_high = 50
                change_low = 30

                [[loops]]
                name = "L"
                sensors = ["H/Liquid"]
                fans = ["H/Top Fan"]
                speed_floor = 80
                fail_safe_duty = 50
            "#,
            // Negative max_integral
            r#"
                [[devices]]
                type = "MockHydro"
                name = "H"
                temp = 4000
                change_high = 50
                change_low = 30

                [[loops]]
                name = "L"
                sensors = ["H/Liquid"]
                fans = ["H/Top Fan"]
                max_integral = -10.0
            "#,
            // Unknown device reference
            r#"
                [[devices]]
                type = "MockHydro"
                name = "H"
                temp = 4000
                change_high = 50
                change_low = 30

                [[loops]]
                name = "L"
                sensors = ["Missing/Liquid"]
                fans = ["H/Top Fan"]
            "#,
            // Duplicate device name
            r#"
                [[devices]]
                type = "MockHydro"
                name = "H"
                temp = 4000
                change_high = 50
                change_low = 30
                [[devices]]
                type = "MockHydro"
                name = "H"
                temp = 4000
                change_high = 50
                change_low = 30
            "#,
            // Slash in device name
            r#"
                [[devices]]
                type = "MockHydro"
                name = "A/B"
                temp = 4000
                change_high = 50
                change_low = 30
            "#,
        ];

        for (idx, content) in cases.iter().enumerate() {
            assert!(
                ConfigManager::parse_and_validate(content, &CliOverrides::default()).is_err(),
                "case {} unexpectedly succeeded",
                idx
            );
        }
    }

    #[test]
    fn test_live_reload_debouncing_and_event_emission() {
        let (_guard, dir_path) = create_temp_dir();
        let config_path = dir_path.join("test_watch.toml");
        let toml_content = r#"
            target = 40.0
            delta = 5
            [[devices]]
            type = "MockHydro"
            name = "TestHydro"
            temp = 4000
            change_high = 50
            change_low = 30

            [[loops]]
            name = "Test Loop"
            sensors = ["TestHydro/Liquid"]
            fans = ["TestHydro/Top Fan"]
        "#;
        fs::write(&config_path, toml_content).unwrap();

        let (initial, rx) =
            ConfigManager::load_and_watch(&config_path, CliOverrides::default()).unwrap();
        assert_eq!(initial.loops[0].target_temp, 40.0);

        thread::sleep(Duration::from_millis(50)); // Ensure OS watcher is registered

        // Rapid burst of writes should coalesce into a single reload event with the latest target.
        fs::write(
            &config_path,
            toml_content.replace("target = 40.0", "target = 44.0"),
        )
        .unwrap();
        fs::write(
            &config_path,
            toml_content.replace("target = 40.0", "target = 46.0"),
        )
        .unwrap();
        fs::write(
            &config_path,
            toml_content.replace("target = 40.0", "target = 48.0"),
        )
        .unwrap();

        let reload_event = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("Should receive reload event");
        assert_eq!(reload_event.updated_setpoints.len(), 1);
        assert_eq!(reload_event.updated_setpoints[0].new_target_temp, 48.0);
        assert!(rx.recv_timeout(Duration::from_millis(250)).is_err());
    }

    #[test]
    fn test_error_absorption() {
        let (_guard, dir_path) = create_temp_dir();
        let config_path = dir_path.join("test_error.toml");
        let toml_content = r#"
            target = 40.0
            [[devices]]
            type = "MockHydro"
            name = "TestHydro"
            temp = 4000
            change_high = 50
            change_low = 30

            [[loops]]
            name = "Test Loop"
            sensors = ["TestHydro/Liquid"]
            fans = ["TestHydro/Top Fan"]
        "#;
        fs::write(&config_path, toml_content).unwrap();

        let (_, rx) = ConfigManager::load_and_watch(&config_path, CliOverrides::default()).unwrap();

        thread::sleep(Duration::from_millis(50)); // Ensure OS watcher is registered

        // Write malformed TOML to disk
        fs::write(&config_path, "invalid [[[ toml === syntax").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());

        // Write out-of-bounds temperature (500°C)
        let out_of_bounds = toml_content.replace("target = 40.0", "target = 500.0");
        fs::write(&config_path, out_of_bounds).unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
    }
}
