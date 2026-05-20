use serde::Deserialize;
use std::fs;
use std::path::Path;

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    pub delta: Option<u8>,
    pub target: Option<f32>,
    pub devices: Vec<DeviceConfig>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(tag = "type")]
pub enum DeviceConfig {
    HydroPlatinum {
        name: String,
        target: Option<f32>,
    },
    CommanderPro {
        name: String,
        regulators: Vec<CommanderRegulatorConfig>,
    },
    MockHydro {
        name: String,
        temp: u16,
        change_high: u8,
        change_low: u8,
        target: Option<f32>,
    },
    MockCommander {
        name: String,
        temp: u16,
        change_high: u8,
        change_low: u8,
        regulators: Vec<CommanderRegulatorConfig>,
    },
}

#[derive(Debug, Deserialize, Clone)]
pub struct CommanderRegulatorConfig {
    pub sensor: u8,
    pub fans: Vec<u8>,
    pub target: Option<f32>,
}

impl Config {
    pub fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self, String> {
        let content = fs::read_to_string(path)
            .map_err(|e| format!("Failed to read config file: {}", e))?;
        toml::from_str(&content)
            .map_err(|e| format!("Failed to parse TOML config: {}", e))
    }
}
