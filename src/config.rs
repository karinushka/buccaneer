use crate::error::{BuccaneerError, BuccaneerResult};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    pub delta: Option<u8>,
    pub target: Option<f32>,
    pub devices: Vec<DeviceConfig>,
    #[serde(default)]
    pub metrics: MetricsConfig,
}

#[derive(Debug, Deserialize, Clone)]
pub struct MetricsConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_port")]
    pub port: u16,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self { enabled: true, port: 9940 }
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
pub enum DeviceConfig {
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
        regulators: Vec<CommanderRegulatorConfig>,
        #[serde(default)]
        temp_labels: HashMap<String, String>,
        #[serde(default)]
        fan_labels: HashMap<String, String>,
    },
    CommanderCore {
        name: String,
        #[serde(default)]
        has_pump: Option<bool>,
        regulators: Vec<CommanderRegulatorConfig>,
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
        regulators: Vec<CommanderRegulatorConfig>,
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
        regulators: Vec<CommanderRegulatorConfig>,
        #[serde(default)]
        temp_labels: HashMap<String, String>,
        #[serde(default)]
        fan_labels: HashMap<String, String>,
    },
}

#[derive(Debug, Deserialize, Clone)]
pub struct CommanderRegulatorConfig {
    pub sensor: u8,
    pub fans: Vec<u8>,
    pub target: Option<f32>,
}

impl Config {
    pub fn load_from_file<P: AsRef<Path>>(path: P) -> BuccaneerResult<Self> {
        let content = fs::read_to_string(path)?;
        let parsed = toml::from_str(&content)
            .map_err(|e| BuccaneerError::Config(format!("Failed to parse TOML config: {}", e)))?;
        Ok(parsed)
    }
}
