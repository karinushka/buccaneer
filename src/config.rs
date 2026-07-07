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
        target: Option<f32>,
        #[serde(default)]
        temp_labels: HashMap<String, String>,
        #[serde(default)]
        fan_labels: HashMap<String, String>,
    },
    CommanderPro {
        name: String,
        regulators: Vec<TomlCommanderRegulatorConfig>,
        #[serde(default)]
        temp_labels: HashMap<String, String>,
        #[serde(default)]
        fan_labels: HashMap<String, String>,
    },
    CommanderCore {
        name: String,
        #[serde(default)]
        has_pump: Option<bool>,
        regulators: Vec<TomlCommanderRegulatorConfig>,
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
        target: Option<f32>,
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
        regulators: Vec<TomlCommanderRegulatorConfig>,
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
        regulators: Vec<TomlCommanderRegulatorConfig>,
        #[serde(default)]
        temp_labels: HashMap<String, String>,
        #[serde(default)]
        fan_labels: HashMap<String, String>,
    },
}

#[derive(Debug, Deserialize, Clone)]
struct TomlCommanderRegulatorConfig {
    pub sensor: u8,
    pub fans: Vec<u8>,
    pub target: Option<f32>,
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

/// A validated, self-describing specification for initializing a hardware cooling device
/// and its associated thermal regulators.
pub struct CoolingLoopSpec {
    pub device_name: String,
    pub regulators: Vec<RegulatorSpec>,
    device_factory: DeviceFactory,
}

impl Clone for CoolingLoopSpec {
    fn clone(&self) -> Self {
        Self {
            device_name: self.device_name.clone(),
            regulators: self.regulators.clone(),
            device_factory: self.device_factory.clone(),
        }
    }
}

impl std::fmt::Debug for CoolingLoopSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoolingLoopSpec")
            .field("device_name", &self.device_name)
            .field("regulators", &self.regulators)
            .finish_non_exhaustive()
    }
}

impl CoolingLoopSpec {
    /// Instantiates the concrete HardwareAdapter (or FakeCoolingDevice in mock mode)
    /// without exposing USB protocols or device-type enums to the caller.
    pub fn open_device(&self) -> BuccaneerResult<Arc<Mutex<dyn CoolingDevice>>> {
        (self.device_factory)()
    }
}

/// Validated specification for initializing a single ThermalRegulator loop.
#[derive(Debug, Clone, PartialEq)]
pub struct RegulatorSpec {
    pub loop_id: String,
    pub sensor_index: Option<u8>,
    pub target_temp: f32,
    pub fan_labels: Vec<String>,
    pub engine_config: RegulatorConfig,
}

/// The authoritative initial domain configuration returned at startup.
#[derive(Debug, Clone)]
pub struct InitialConfig {
    pub cooling_loops: Vec<CoolingLoopSpec>,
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
    pub loop_id: String,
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
                                                        .cooling_loops
                                                        .iter()
                                                        .flat_map(|loop_spec| {
                                                            loop_spec.regulators.iter().map(|r| {
                                                                LoopSetpointUpdate {
                                                                    loop_id: r.loop_id.clone(),
                                                                    new_target_temp: r.target_temp,
                                                                }
                                                            })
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

        let mut cooling_loops = Vec::new();

        for dev_cfg in toml_cfg.devices {
            match dev_cfg {
                TomlDeviceConfig::HydroPlatinum {
                    name,
                    target,
                    temp_labels,
                    fan_labels,
                } => {
                    if overrides.mock_mode {
                        continue;
                    }
                    let target_val = overrides.target_temp.or(target).unwrap_or(global_target);
                    if !(0.0..=100.0).contains(&target_val) {
                        return Err(BuccaneerError::Config(format!(
                            "Invalid target temp for '{}': {}",
                            name, target_val
                        )));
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

                    let s_label = temp_labels
                        .get("temp")
                        .cloned()
                        .unwrap_or_else(|| "Liquid".to_string());
                    let f_labels = vec![
                        fan_labels
                            .get("fan1")
                            .cloned()
                            .unwrap_or_else(|| "Top Fan".to_string()),
                        fan_labels
                            .get("fan2")
                            .cloned()
                            .unwrap_or_else(|| "Bottom Fan".to_string()),
                        fan_labels
                            .get("pump")
                            .cloned()
                            .unwrap_or_else(|| "Pump".to_string()),
                    ];
                    let engine_config = RegulatorConfig {
                        name: name.clone(),
                        sensors: SensorWeighting::Single(s_label),
                        strategy: RegulationStrategy::Pid {
                            kp: 8.0,
                            ki: 0.4,
                            kd: 4.0,
                            setpoint: target_val,
                            max_integral: 50.0,
                        },
                        speed_floor: FanDuty::new(20).unwrap(),
                        fail_safe_duty: FanDuty::new(100).unwrap(),
                        sensor_timeout: Duration::from_secs(10),
                        max_tick_delta: Duration::from_secs(30),
                        max_slew_rate_per_sec: None,
                    };
                    let reg_spec = RegulatorSpec {
                        loop_id: name.clone(),
                        sensor_index: None,
                        target_temp: target_val,
                        fan_labels: f_labels,
                        engine_config,
                    };
                    cooling_loops.push(CoolingLoopSpec {
                        device_name: name,
                        regulators: vec![reg_spec],
                        device_factory,
                    });
                }
                TomlDeviceConfig::CommanderPro {
                    name,
                    regulators,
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

                    let mut reg_specs = Vec::new();
                    for reg_cfg in regulators {
                        let target_val = overrides
                            .target_temp
                            .or(reg_cfg.target)
                            .unwrap_or(global_target);
                        if !(0.0..=100.0).contains(&target_val) {
                            return Err(BuccaneerError::Config(format!(
                                "Invalid target temp in '{}': {}",
                                name, target_val
                            )));
                        }
                        let loop_id = format!("{} [Sensor {}]", name, reg_cfg.sensor);
                        let s_label = temp_labels
                            .get(&reg_cfg.sensor.to_string())
                            .cloned()
                            .unwrap_or_else(|| format!("Temp {}", reg_cfg.sensor));
                        let f_labels: Vec<String> = reg_cfg
                            .fans
                            .iter()
                            .map(|f| {
                                fan_labels
                                    .get(&f.to_string())
                                    .cloned()
                                    .unwrap_or_else(|| format!("Fan {}", f))
                            })
                            .collect();

                        let engine_config = RegulatorConfig {
                            name: loop_id.clone(),
                            sensors: SensorWeighting::Single(s_label),
                            strategy: RegulationStrategy::Pid {
                                kp: 8.0,
                                ki: 0.4,
                                kd: 4.0,
                                setpoint: target_val,
                                max_integral: 50.0,
                            },
                            speed_floor: FanDuty::new(20).unwrap(),
                            fail_safe_duty: FanDuty::new(100).unwrap(),
                            sensor_timeout: Duration::from_secs(10),
                            max_tick_delta: Duration::from_secs(30),
                            max_slew_rate_per_sec: None,
                        };
                        reg_specs.push(RegulatorSpec {
                            loop_id,
                            sensor_index: Some(reg_cfg.sensor),
                            target_temp: target_val,
                            fan_labels: f_labels,
                            engine_config,
                        });
                    }
                    cooling_loops.push(CoolingLoopSpec {
                        device_name: name,
                        regulators: reg_specs,
                        device_factory,
                    });
                }
                TomlDeviceConfig::CommanderCore {
                    name,
                    has_pump,
                    regulators,
                    temp_labels,
                    fan_labels,
                } => {
                    if overrides.mock_mode {
                        continue;
                    }
                    let has_pump_val = has_pump.unwrap_or(false);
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

                    let mut reg_specs = Vec::new();
                    for reg_cfg in regulators {
                        let target_val = overrides
                            .target_temp
                            .or(reg_cfg.target)
                            .unwrap_or(global_target);
                        if !(0.0..=100.0).contains(&target_val) {
                            return Err(BuccaneerError::Config(format!(
                                "Invalid target temp in '{}': {}",
                                name, target_val
                            )));
                        }
                        let loop_id = format!("{} [Sensor {}]", name, reg_cfg.sensor);
                        let s_label = temp_labels
                            .get(&reg_cfg.sensor.to_string())
                            .cloned()
                            .unwrap_or_else(|| {
                                if has_pump_val && reg_cfg.sensor == 0 {
                                    "Water Temp".to_string()
                                } else {
                                    format!(
                                        "Temp {}",
                                        if has_pump_val {
                                            reg_cfg.sensor
                                        } else {
                                            reg_cfg.sensor + 1
                                        }
                                    )
                                }
                            });
                        let f_labels: Vec<String> = reg_cfg
                            .fans
                            .iter()
                            .map(|f| {
                                fan_labels.get(&f.to_string()).cloned().unwrap_or_else(|| {
                                    if has_pump_val && *f == 0 {
                                        "Pump Speed".to_string()
                                    } else {
                                        format!("Fan {}", if has_pump_val { *f } else { *f + 1 })
                                    }
                                })
                            })
                            .collect();

                        let engine_config = RegulatorConfig {
                            name: loop_id.clone(),
                            sensors: SensorWeighting::Single(s_label),
                            strategy: RegulationStrategy::Pid {
                                kp: 8.0,
                                ki: 0.4,
                                kd: 4.0,
                                setpoint: target_val,
                                max_integral: 50.0,
                            },
                            speed_floor: FanDuty::new(20).unwrap(),
                            fail_safe_duty: FanDuty::new(100).unwrap(),
                            sensor_timeout: Duration::from_secs(10),
                            max_tick_delta: Duration::from_secs(30),
                            max_slew_rate_per_sec: None,
                        };
                        reg_specs.push(RegulatorSpec {
                            loop_id,
                            sensor_index: Some(reg_cfg.sensor),
                            target_temp: target_val,
                            fan_labels: f_labels,
                            engine_config,
                        });
                    }
                    cooling_loops.push(CoolingLoopSpec {
                        device_name: name,
                        regulators: reg_specs,
                        device_factory,
                    });
                }
                TomlDeviceConfig::MockHydro {
                    name,
                    temp,
                    change_high,
                    change_low,
                    target,
                    temp_labels,
                    fan_labels,
                } => {
                    let target_val = overrides.target_temp.or(target).unwrap_or(global_target);
                    if !(0.0..=100.0).contains(&target_val) {
                        return Err(BuccaneerError::Config(format!(
                            "Invalid target temp for '{}': {}",
                            name, target_val
                        )));
                    }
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

                    let s_label = temp_labels
                        .get("temp")
                        .cloned()
                        .unwrap_or_else(|| "Liquid".to_string());
                    let f_labels = vec![
                        fan_labels
                            .get("fan1")
                            .cloned()
                            .unwrap_or_else(|| "Top Fan".to_string()),
                        fan_labels
                            .get("fan2")
                            .cloned()
                            .unwrap_or_else(|| "Bottom Fan".to_string()),
                        fan_labels
                            .get("pump")
                            .cloned()
                            .unwrap_or_else(|| "Pump".to_string()),
                    ];
                    let engine_config = RegulatorConfig {
                        name: name.clone(),
                        sensors: SensorWeighting::Single(s_label),
                        strategy: RegulationStrategy::Pid {
                            kp: 8.0,
                            ki: 0.4,
                            kd: 4.0,
                            setpoint: target_val,
                            max_integral: 50.0,
                        },
                        speed_floor: FanDuty::new(20).unwrap(),
                        fail_safe_duty: FanDuty::new(100).unwrap(),
                        sensor_timeout: Duration::from_secs(10),
                        max_tick_delta: Duration::from_secs(30),
                        max_slew_rate_per_sec: None,
                    };
                    let reg_spec = RegulatorSpec {
                        loop_id: name.clone(),
                        sensor_index: None,
                        target_temp: target_val,
                        fan_labels: f_labels,
                        engine_config,
                    };
                    cooling_loops.push(CoolingLoopSpec {
                        device_name: name,
                        regulators: vec![reg_spec],
                        device_factory,
                    });
                }
                TomlDeviceConfig::MockCommander {
                    name,
                    temp,
                    change_high,
                    change_low,
                    regulators,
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

                    let mut reg_specs = Vec::new();
                    for reg_cfg in regulators {
                        let target_val = overrides
                            .target_temp
                            .or(reg_cfg.target)
                            .unwrap_or(global_target);
                        if !(0.0..=100.0).contains(&target_val) {
                            return Err(BuccaneerError::Config(format!(
                                "Invalid target temp in '{}': {}",
                                name, target_val
                            )));
                        }
                        let loop_id = format!("{} [Sensor {}]", name, reg_cfg.sensor);
                        let s_label = temp_labels
                            .get(&reg_cfg.sensor.to_string())
                            .cloned()
                            .unwrap_or_else(|| format!("Temp {}", reg_cfg.sensor));
                        let f_labels: Vec<String> = reg_cfg
                            .fans
                            .iter()
                            .map(|f| {
                                fan_labels
                                    .get(&f.to_string())
                                    .cloned()
                                    .unwrap_or_else(|| format!("Fan {}", f))
                            })
                            .collect();

                        let engine_config = RegulatorConfig {
                            name: loop_id.clone(),
                            sensors: SensorWeighting::Single(s_label),
                            strategy: RegulationStrategy::Pid {
                                kp: 8.0,
                                ki: 0.4,
                                kd: 4.0,
                                setpoint: target_val,
                                max_integral: 50.0,
                            },
                            speed_floor: FanDuty::new(20).unwrap(),
                            fail_safe_duty: FanDuty::new(100).unwrap(),
                            sensor_timeout: Duration::from_secs(10),
                            max_tick_delta: Duration::from_secs(30),
                            max_slew_rate_per_sec: None,
                        };
                        reg_specs.push(RegulatorSpec {
                            loop_id,
                            sensor_index: Some(reg_cfg.sensor),
                            target_temp: target_val,
                            fan_labels: f_labels,
                            engine_config,
                        });
                    }
                    cooling_loops.push(CoolingLoopSpec {
                        device_name: name,
                        regulators: reg_specs,
                        device_factory,
                    });
                }
                TomlDeviceConfig::MockCommanderCore {
                    name,
                    has_pump,
                    temp,
                    change_high,
                    change_low,
                    regulators,
                    temp_labels,
                    fan_labels,
                } => {
                    let has_pump_val = has_pump.unwrap_or(false);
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

                    let mut reg_specs = Vec::new();
                    for reg_cfg in regulators {
                        let target_val = overrides
                            .target_temp
                            .or(reg_cfg.target)
                            .unwrap_or(global_target);
                        if !(0.0..=100.0).contains(&target_val) {
                            return Err(BuccaneerError::Config(format!(
                                "Invalid target temp in '{}': {}",
                                name, target_val
                            )));
                        }
                        let loop_id = format!("{} [Sensor {}]", name, reg_cfg.sensor);
                        let s_label = temp_labels
                            .get(&reg_cfg.sensor.to_string())
                            .cloned()
                            .unwrap_or_else(|| {
                                if has_pump_val && reg_cfg.sensor == 0 {
                                    "Water Temp".to_string()
                                } else {
                                    format!(
                                        "Temp {}",
                                        if has_pump_val {
                                            reg_cfg.sensor
                                        } else {
                                            reg_cfg.sensor + 1
                                        }
                                    )
                                }
                            });
                        let f_labels: Vec<String> = reg_cfg
                            .fans
                            .iter()
                            .map(|f| {
                                fan_labels.get(&f.to_string()).cloned().unwrap_or_else(|| {
                                    if has_pump_val && *f == 0 {
                                        "Pump Speed".to_string()
                                    } else {
                                        format!("Fan {}", if has_pump_val { *f } else { *f + 1 })
                                    }
                                })
                            })
                            .collect();

                        let engine_config = RegulatorConfig {
                            name: loop_id.clone(),
                            sensors: SensorWeighting::Single(s_label),
                            strategy: RegulationStrategy::Pid {
                                kp: 8.0,
                                ki: 0.4,
                                kd: 4.0,
                                setpoint: target_val,
                                max_integral: 50.0,
                            },
                            speed_floor: FanDuty::new(20).unwrap(),
                            fail_safe_duty: FanDuty::new(100).unwrap(),
                            sensor_timeout: Duration::from_secs(10),
                            max_tick_delta: Duration::from_secs(30),
                            max_slew_rate_per_sec: None,
                        };
                        reg_specs.push(RegulatorSpec {
                            loop_id,
                            sensor_index: Some(reg_cfg.sensor),
                            target_temp: target_val,
                            fan_labels: f_labels,
                            engine_config,
                        });
                    }
                    cooling_loops.push(CoolingLoopSpec {
                        device_name: name,
                        regulators: reg_specs,
                        device_factory,
                    });
                }
            }
        }

        if overrides.mock_mode && cooling_loops.is_empty() {
            warn!(
                "Mock mode active but no mock devices in config. Synthesizing default mock hydro loop."
            );
            let name = "Default Mock Hydro".to_string();
            let target_val = global_target;
            let device_factory: DeviceFactory = Arc::new(move || {
                let mock_dev = crate::hydro_platinum::MockHydroDevice::new(4000, 50, 30);
                let hydro = crate::hydro_platinum::HydroPlatinum::new(
                    mock_dev,
                    HashMap::new(),
                    HashMap::new(),
                )?;
                Ok(Arc::new(Mutex::new(hydro)))
            });
            let engine_config = RegulatorConfig {
                name: name.clone(),
                sensors: SensorWeighting::Single("Liquid".to_string()),
                strategy: RegulationStrategy::Pid {
                    kp: 8.0,
                    ki: 0.4,
                    kd: 4.0,
                    setpoint: target_val,
                    max_integral: 50.0,
                },
                speed_floor: FanDuty::new(20).unwrap(),
                fail_safe_duty: FanDuty::new(100).unwrap(),
                sensor_timeout: Duration::from_secs(10),
                max_tick_delta: Duration::from_secs(30),
                max_slew_rate_per_sec: None,
            };
            let reg_spec = RegulatorSpec {
                loop_id: name.clone(),
                sensor_index: None,
                target_temp: target_val,
                fan_labels: vec![
                    "Top Fan".to_string(),
                    "Bottom Fan".to_string(),
                    "Pump".to_string(),
                ],
                engine_config,
            };
            cooling_loops.push(CoolingLoopSpec {
                device_name: name,
                regulators: vec![reg_spec],
                device_factory,
            });
        }

        Ok(InitialConfig {
            cooling_loops,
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
        "#;
        fs::write(&config_path, toml_content).unwrap();

        let overrides = CliOverrides {
            target_temp: Some(50.0), // Should override 35.0
            delta_secs: Some(2),     // Should override 10
            mock_mode: true,
        };

        let initial = ConfigManager::load_only(&config_path, overrides).unwrap();
        assert_eq!(initial.tick_rate, Duration::from_secs(2));
        assert_eq!(initial.cooling_loops.len(), 1);
        assert_eq!(initial.cooling_loops[0].regulators[0].target_temp, 50.0);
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
        assert_eq!(initial.cooling_loops.len(), 1);
        assert_eq!(initial.cooling_loops[0].device_name, "Default Mock Hydro");

        // Ensure device factory successfully creates the mock device in memory!
        let dev_res = initial.cooling_loops[0].open_device();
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
        "#;
        fs::write(&config_path, toml_content).unwrap();

        let (initial, rx) =
            ConfigManager::load_and_watch(&config_path, CliOverrides::default()).unwrap();
        assert_eq!(initial.cooling_loops[0].regulators[0].target_temp, 40.0);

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
