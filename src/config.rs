use crate::cooler::{CoolingDevice, FanDuty};
use crate::error::{BuccaneerError, BuccaneerResult};
use crate::regulator::{RegulationStrategy, RegulatorConfig, SensorWeighting};
use log::warn;
use notify::{EventKind, RecursiveMode, Watcher};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

// --- Private TOML Deserialization Structs (Hidden behind the seam) ---

#[derive(Debug, Deserialize, Clone)]
struct TomlConfig {
    pub delta: Option<u8>,
    pub target: Option<f32>,
    #[serde(default)]
    pub devices: Vec<TomlDeviceConfig>,
    #[serde(default)]
    pub loops: Vec<TomlLoopConfig>,
    #[serde(default)]
    pub metrics: TomlMetricsConfig,
}

#[derive(Debug, Deserialize, Clone)]
struct TomlMetricsConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_port")]
    pub port: u16,
}

impl Default for TomlMetricsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port: 9940,
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_port() -> u16 {
    9940
}

#[derive(Debug, Deserialize, Clone)]
#[serde(tag = "type")]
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

#[derive(Debug, Deserialize, Clone)]
struct TomlLoopConfig {
    pub name: String,
    pub target: Option<f32>,
    pub sensors: Vec<String>,
    pub fans: Vec<String>,
    pub speed_floor: Option<u8>,
    pub fail_safe_duty: Option<u8>,
    pub kp: Option<f32>,
    pub ki: Option<f32>,
    pub kd: Option<f32>,
    pub max_integral: Option<f32>,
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

/// Specification for initializing a physical hardware device.
pub struct DeviceSpec {
    pub name: String,
    pub temp_labels: HashMap<String, String>,
    pub fan_labels: HashMap<String, String>,
    device_factory: DeviceFactory,
}

impl Clone for DeviceSpec {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            temp_labels: self.temp_labels.clone(),
            fan_labels: self.fan_labels.clone(),
            device_factory: self.device_factory.clone(),
        }
    }
}

impl std::fmt::Debug for DeviceSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceSpec")
            .field("name", &self.name)
            .field("temp_labels", &self.temp_labels)
            .field("fan_labels", &self.fan_labels)
            .finish_non_exhaustive()
    }
}

impl DeviceSpec {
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

        let watch_target = if let Some(parent) = path_buf.parent() {
            if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            }
        } else {
            Path::new(".")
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
            for res in watch_rx {
                match res {
                    Ok(event) => {
                        if matches!(event.kind, EventKind::Modify(_) | EventKind::Create(_)) {
                            let mut is_our_file = false;
                            for p in &event.paths {
                                if let (Ok(canonical_p), Ok(canonical_target)) =
                                    (p.canonicalize(), path_buf.canonicalize())
                                {
                                    if canonical_p == canonical_target {
                                        is_our_file = true;
                                        break;
                                    }
                                } else if p.file_name() == path_buf.file_name() {
                                    is_our_file = true;
                                    break;
                                }
                            }

                            if is_our_file {
                                thread::sleep(Duration::from_millis(100)); // Debounce editor atomic saves

                                match fs::read_to_string(&path_buf) {
                                    Ok(content) => {
                                        match Self::parse_and_validate(&content, &overrides) {
                                            Ok(new_config) => {
                                                let updated_setpoints: Vec<LoopSetpointUpdate> =
                                                    new_config
                                                        .loops
                                                        .iter()
                                                        .map(|l| LoopSetpointUpdate {
                                                            loop_name: l.name.clone(),
                                                            new_target_temp: l.target_temp,
                                                        })
                                                        .collect();

                                                let reload_event = ConfigReloadEvent {
                                                    tick_rate: new_config.tick_rate,
                                                    updated_setpoints,
                                                };
                                                if tx.send(reload_event).is_err() {
                                                    return; // Receiver dropped
                                                }
                                            }
                                            Err(err) => {
                                                warn!(
                                                    "Config reload validation failed (error absorbed, keeping old config): {}",
                                                    err
                                                );
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        warn!(
                                            "Failed to read modified config file (error absorbed): {}",
                                            err
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        warn!("Watch error: {}", e);
                    }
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

        let delta_val = overrides.delta_secs.or(toml_cfg.delta).unwrap_or(5);
        let tick_rate = Duration::from_secs(delta_val as u64);

        let global_target = overrides.target_temp.or(toml_cfg.target).unwrap_or(42.0);
        if !(0.0..=100.0).contains(&global_target) {
            return Err(BuccaneerError::Config(
                "Target temperature must be between 0.0 and 100.0 °C".to_string(),
            ));
        }

        let mut devices = Vec::new();

        for dev_cfg in toml_cfg.devices {
            match dev_cfg {
                TomlDeviceConfig::HydroPlatinum {
                    name,
                    temp_labels,
                    fan_labels,
                } => {
                    if overrides.mock_mode {
                        continue;
                    }
                    let name_clone = name.clone();
                    let temp_labels_clone = temp_labels.clone();
                    let fan_labels_clone = fan_labels.clone();
                    let device_factory: DeviceFactory = Arc::new(move || {
                        let dev = crate::cooler::open_device(&name_clone)?;
                        let platinum = crate::hydro_platinum::HydroPlatinum::new(
                            dev,
                            temp_labels_clone.clone(),
                            fan_labels_clone.clone(),
                        )?;
                        Ok(Arc::new(Mutex::new(platinum)))
                    });
                    devices.push(DeviceSpec {
                        name,
                        temp_labels,
                        fan_labels,
                        device_factory,
                    });
                }
                TomlDeviceConfig::CommanderPro {
                    name,
                    temp_labels,
                    fan_labels,
                } => {
                    if overrides.mock_mode {
                        continue;
                    }
                    let name_clone = name.clone();
                    let temp_labels_clone = temp_labels.clone();
                    let fan_labels_clone = fan_labels.clone();
                    let device_factory: DeviceFactory = Arc::new(move || {
                        let dev = crate::cooler::open_device(&name_clone)?;
                        let commander = crate::commander_pro::CommanderPro::new(
                            dev,
                            temp_labels_clone.clone(),
                            fan_labels_clone.clone(),
                        )?;
                        Ok(Arc::new(Mutex::new(commander)))
                    });
                    devices.push(DeviceSpec {
                        name,
                        temp_labels,
                        fan_labels,
                        device_factory,
                    });
                }
                TomlDeviceConfig::CommanderCore {
                    name,
                    has_pump,
                    temp_labels,
                    fan_labels,
                } => {
                    if overrides.mock_mode {
                        continue;
                    }
                    let name_clone = name.clone();
                    let temp_labels_clone = temp_labels.clone();
                    let fan_labels_clone = fan_labels.clone();
                    let device_factory: DeviceFactory = Arc::new(move || {
                        let dev = crate::cooler::open_device(&name_clone)?;
                        let commander = crate::commander_core::CommanderCore::new(
                            dev,
                            &name_clone,
                            has_pump,
                            temp_labels_clone.clone(),
                            fan_labels_clone.clone(),
                        )?;
                        Ok(Arc::new(Mutex::new(commander)))
                    });
                    devices.push(DeviceSpec {
                        name,
                        temp_labels,
                        fan_labels,
                        device_factory,
                    });
                }
                TomlDeviceConfig::MockHydro {
                    name,
                    temp,
                    change_high,
                    change_low,
                    temp_labels,
                    fan_labels,
                } => {
                    let temp_labels_clone = temp_labels.clone();
                    let fan_labels_clone = fan_labels.clone();
                    let device_factory: DeviceFactory = Arc::new(move || {
                        let mock_dev = crate::hydro_platinum::MockHydroDevice::new(
                            temp,
                            change_high,
                            change_low,
                        );
                        let platinum = crate::hydro_platinum::HydroPlatinum::new(
                            mock_dev,
                            temp_labels_clone.clone(),
                            fan_labels_clone.clone(),
                        )?;
                        Ok(Arc::new(Mutex::new(platinum)))
                    });
                    devices.push(DeviceSpec {
                        name,
                        temp_labels,
                        fan_labels,
                        device_factory,
                    });
                }
                TomlDeviceConfig::MockCommander {
                    name,
                    temp,
                    change_high,
                    change_low,
                    temp_labels,
                    fan_labels,
                } => {
                    let temp_labels_clone = temp_labels.clone();
                    let fan_labels_clone = fan_labels.clone();
                    let device_factory: DeviceFactory = Arc::new(move || {
                        let mock_dev = crate::commander_pro::MockCommanderDevice::new(
                            temp,
                            change_high,
                            change_low,
                        );
                        let commander = crate::commander_pro::CommanderPro::new(
                            mock_dev,
                            temp_labels_clone.clone(),
                            fan_labels_clone.clone(),
                        )?;
                        Ok(Arc::new(Mutex::new(commander)))
                    });
                    devices.push(DeviceSpec {
                        name,
                        temp_labels,
                        fan_labels,
                        device_factory,
                    });
                }
                TomlDeviceConfig::MockCommanderCore {
                    name,
                    has_pump,
                    temp,
                    change_high,
                    change_low,
                    temp_labels,
                    fan_labels,
                } => {
                    let name_clone = name.clone();
                    let temp_labels_clone = temp_labels.clone();
                    let fan_labels_clone = fan_labels.clone();
                    let device_factory: DeviceFactory = Arc::new(move || {
                        let mock_dev = crate::commander_core::MockCommanderCoreDevice::new(
                            temp,
                            change_high,
                            change_low,
                        );
                        let commander = crate::commander_core::CommanderCore::new(
                            mock_dev,
                            &name_clone,
                            has_pump,
                            temp_labels_clone.clone(),
                            fan_labels_clone.clone(),
                        )?;
                        Ok(Arc::new(Mutex::new(commander)))
                    });
                    devices.push(DeviceSpec {
                        name,
                        temp_labels,
                        fan_labels,
                        device_factory,
                    });
                }
            }
        }

        let mut loops = Vec::new();

        for loop_cfg in toml_cfg.loops {
            let target_val = overrides
                .target_temp
                .or(loop_cfg.target)
                .unwrap_or(global_target);
            if !(0.0..=100.0).contains(&target_val) {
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

            let sensors = loop_cfg.sensors.clone();
            let sensor_weighting = if sensors.len() == 1 {
                SensorWeighting::Single(sensors[0].clone())
            } else {
                SensorWeighting::Max(sensors.clone())
            };

            let speed_floor = FanDuty::new(loop_cfg.speed_floor.unwrap_or(20))?;
            let fail_safe_duty = FanDuty::new(loop_cfg.fail_safe_duty.unwrap_or(100))?;

            let kp = loop_cfg.kp.unwrap_or(8.0);
            let ki = loop_cfg.ki.unwrap_or(0.4);
            let kd = loop_cfg.kd.unwrap_or(4.0);
            let max_integral = loop_cfg.max_integral.unwrap_or(200.0);

            let engine_config = RegulatorConfig {
                name: loop_cfg.name.clone(),
                sensors: sensor_weighting,
                strategy: RegulationStrategy::Pid {
                    kp,
                    ki,
                    kd,
                    setpoint: target_val,
                    max_integral,
                },
                speed_floor,
                fail_safe_duty,
                sensor_timeout: Duration::from_secs(10),
                max_tick_delta: Duration::from_secs(30),
                max_slew_rate_per_sec: None,
            };

            loops.push(LoopSpec {
                name: loop_cfg.name,
                sensors,
                target_temp: target_val,
                fans: loop_cfg.fans,
                engine_config,
            });
        }

        // --- Mock Mode Fallbacks ---
        if overrides.mock_mode && devices.is_empty() {
            warn!(
                "Mock mode active but no mock devices in config. Synthesizing default mock hydro device and loop."
            );
            let dev_name = "Default Mock Hydro".to_string();
            let device_factory: DeviceFactory = Arc::new(move || {
                let mock_dev = crate::hydro_platinum::MockHydroDevice::new(4000, 50, 30);
                let hydro = crate::hydro_platinum::HydroPlatinum::new(
                    mock_dev,
                    HashMap::new(),
                    HashMap::new(),
                )?;
                Ok(Arc::new(Mutex::new(hydro)))
            });
            devices.push(DeviceSpec {
                name: dev_name.clone(),
                temp_labels: HashMap::new(),
                fan_labels: HashMap::new(),
                device_factory,
            });

            // Synthesize loop targeting the synthesized mock device
            let loop_name = "Default Mock Loop".to_string();
            let target_val = global_target;
            let sensors = vec![format!("{}/Liquid", dev_name)];
            let fans = vec![
                format!("{}/Top Fan", dev_name),
                format!("{}/Bottom Fan", dev_name),
                format!("{}/Pump", dev_name),
            ];
            let engine_config = RegulatorConfig {
                name: loop_name.clone(),
                sensors: SensorWeighting::Single(sensors[0].clone()),
                strategy: RegulationStrategy::Pid {
                    kp: 8.0,
                    ki: 0.4,
                    kd: 4.0,
                    setpoint: target_val,
                    max_integral: 200.0,
                },
                speed_floor: FanDuty::new(20).unwrap(),
                fail_safe_duty: FanDuty::new(100).unwrap(),
                sensor_timeout: Duration::from_secs(10),
                max_tick_delta: Duration::from_secs(30),
                max_slew_rate_per_sec: None,
            };
            loops.push(LoopSpec {
                name: loop_name,
                sensors,
                target_temp: target_val,
                fans,
                engine_config,
            });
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::SystemTime;

    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn create_temp_dir() -> (TempDirGuard, PathBuf) {
        let unique_id = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir_path = std::env::temp_dir().join(format!("buccaneer_test_{}", unique_id));
        fs::create_dir_all(&dir_path).unwrap();
        (TempDirGuard(dir_path.clone()), dir_path)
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
    fn test_mock_fallback_synthesis() {
        let (_guard, dir_path) = create_temp_dir();
        let config_path = dir_path.join("test_mock_fallback.toml");
        let toml_content = r#"
            target = 40.0
            [[devices]]
            type = "HydroPlatinum"
            name = "PhysicalHydro"
        "#;
        fs::write(&config_path, toml_content).unwrap();

        let overrides = CliOverrides {
            target_temp: None,
            delta_secs: None,
            mock_mode: true,
        };

        // Since physical devices are ignored in mock_mode, it synthesizes default MockHydro!
        let initial = ConfigManager::load_only(&config_path, overrides).unwrap();
        assert_eq!(initial.devices.len(), 1);
        assert_eq!(initial.devices[0].name, "Default Mock Hydro");
        assert_eq!(initial.loops.len(), 1);
        assert_eq!(initial.loops[0].name, "Default Mock Loop");

        // Ensure device factory successfully creates the mock device in memory!
        let dev_res = initial.devices[0].open_device();
        assert!(dev_res.is_ok());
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

        // Modify file on disk
        let updated_content = toml_content.replace("target = 40.0", "target = 48.0");
        fs::write(&config_path, updated_content).unwrap();

        // Wait for debounced watcher notification
        let reload_event = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("Should receive reload event");
        assert_eq!(reload_event.updated_setpoints.len(), 1);
        assert_eq!(reload_event.updated_setpoints[0].new_target_temp, 48.0);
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

        // Assert no event is received within 500ms (error absorbed!)
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());

        // Write out-of-bounds temperature (500°C)
        let out_of_bounds = toml_content.replace("target = 40.0", "target = 500.0");
        fs::write(&config_path, out_of_bounds).unwrap();

        // Assert no event is received within 500ms (error absorbed!)
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
    }
}
