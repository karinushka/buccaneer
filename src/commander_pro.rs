use log::debug;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::cooler::{Cooler, REPORT_LENGTH, Sensor};
use crate::error::{BuccaneerError, BuccaneerResult};

#[derive(Debug)]
#[repr(u8)]
enum Command {
    GetFirmware = 0x02,
    GetBootloader = 0x06,

    GetTempConfig = 0x10,
    GetTemp = 0x11,
    GetFanModes = 0x20,
    GetFanRpm = 0x21,
    SetFanDuty = 0x23,
}

impl TryFrom<u8> for Command {
    type Error = BuccaneerError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Ok(match value {
            0x02 => Command::GetFirmware,
            0x06 => Command::GetBootloader,
            0x10 => Command::GetTempConfig,
            0x11 => Command::GetTemp,
            0x20 => Command::GetFanModes,
            0x21 => Command::GetFanRpm,
            0x23 => Command::SetFanDuty,
            _ => {
                return Err(BuccaneerError::Protocol(format!(
                    "Invalid command byte: {:02x}",
                    value
                )));
            }
        })
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum FanMode {
    Off = 0,
    Dc = 1,
    Pwm = 2,
}

/// Represents a Corsair Commander Pro device.
pub struct CommanderPro<C: Cooler> {
    inner: Arc<Mutex<InnerCommanderPro<C>>>,
}

#[derive(Debug)]
struct InnerCommanderPro<C: Cooler> {
    cooler: C,
    fw_version: String,
    boot_loader: String,
    sensors: Vec<bool>,
    fans: Vec<FanMode>,
    temp_labels: HashMap<u8, String>,
    fan_labels: HashMap<u8, String>,
}

impl<C: Cooler + 'static> CommanderPro<C> {
    /// Sends a command to the Commander Pro device and reads its response.
    fn send_command(
        cooler: &mut C,
        command: Command,
        data: Option<&[u8]>,
    ) -> BuccaneerResult<Vec<u8>> {
        cooler.clear_enqueued_reports()?;

        let mut buf = [0u8; REPORT_LENGTH + 1];
        buf[0] = 0x00; // Report ID (or 0)
        buf[1] = command as u8;
        if let Some(data) = data {
            buf[2..2 + data.len()].copy_from_slice(data);
        }

        cooler.write(&buf[..])?;

        let mut output = vec![0u8; REPORT_LENGTH];
        if 0 == cooler.read(&mut output[..])? {
            debug!("Short read!");
        }
        Ok(output)
    }

    /// Creates a new `CommanderPro` instance.
    pub fn new(
        mut cooler: C,
        temp_labels: HashMap<String, String>,
        fan_labels: HashMap<String, String>,
    ) -> BuccaneerResult<Self> {
        cooler.set_blocking_mode(false)?;

        let fw_version = Self::send_command(&mut cooler, Command::GetFirmware, None)?
            .into_iter()
            .skip(1)
            .take(3)
            .map(|d| format!("{d}"))
            .collect::<Vec<_>>()
            .join(".");
        let boot_loader = Self::send_command(&mut cooler, Command::GetBootloader, None)?
            .into_iter()
            .skip(1)
            .take(2)
            .map(|d| format!("{d}"))
            .collect::<Vec<_>>()
            .join(".");
        let sensors = Self::send_command(&mut cooler, Command::GetTempConfig, None)?
            .into_iter()
            .skip(1)
            .take(4)
            .map(|s| s != 0)
            .collect::<Vec<_>>();

        let fans = Self::send_command(&mut cooler, Command::GetFanModes, None)?
            .into_iter()
            .skip(1)
            .take(6)
            .map(|f| match f {
                1 => FanMode::Dc,
                2 => FanMode::Pwm,
                _ => FanMode::Off,
            })
            .collect::<Vec<_>>();

        let parsed_temp_labels = temp_labels
            .into_iter()
            .filter_map(|(k, v)| k.parse::<u8>().ok().map(|k_u8| (k_u8, v)))
            .collect::<HashMap<u8, String>>();

        let parsed_fan_labels = fan_labels
            .into_iter()
            .filter_map(|(k, v)| k.parse::<u8>().ok().map(|k_u8| (k_u8, v)))
            .collect::<HashMap<u8, String>>();

        Ok(CommanderPro {
            inner: Arc::new(Mutex::new(InnerCommanderPro {
                cooler,
                fw_version,
                boot_loader,
                sensors,
                fans,
                temp_labels: parsed_temp_labels,
                fan_labels: parsed_fan_labels,
            })),
        })
    }

    #[allow(dead_code)]
    pub fn sensors(&self) -> usize {
        self.inner.lock().unwrap().sensors.len()
    }

    #[allow(dead_code)]
    pub fn fans(&self) -> usize {
        self.inner.lock().unwrap().fans.len()
    }

    /// Creates a `CommanderSensor` instance configured to read temperature from a specific sensor
    /// and control a specified set of fans.
    pub fn get_sensor(&self, sensor: u8, fans: Vec<u8>) -> Box<dyn Sensor> {
        Box::new(CommanderSensor {
            commander: self.clone(),
            temp_sensor: sensor,
            fans,
        })
    }

    /// Retrieves the current RPM (Revolutions Per Minute) of a specific fan.
    pub fn get_fan_speed(&self, fan: u8) -> BuccaneerResult<u16> {
        let mut inner = self.inner.lock().unwrap();
        let fans_len = inner.fans.len();
        if fan >= fans_len as u8 {
            return Err(BuccaneerError::IndexOutOfBounds {
                name: "fan",
                index: fan as usize,
                len: fans_len,
            });
        }

        let out = Self::send_command(&mut inner.cooler, Command::GetFanRpm, Some(&[fan]))?;
        let rpm = u16::from_be_bytes([out[1], out[2]]);
        debug!("fan: {fan} {rpm}");
        Ok(rpm)
    }

    /// Retrieves the current temperature from a specific sensor.
    pub fn get_temperature(&self, sensor: u8) -> BuccaneerResult<f32> {
        let mut inner = self.inner.lock().unwrap();
        let sensors_len = inner.sensors.len();
        if sensor >= sensors_len as u8 {
            return Err(BuccaneerError::IndexOutOfBounds {
                name: "sensor",
                index: sensor as usize,
                len: sensors_len,
            });
        }

        let out = Self::send_command(&mut inner.cooler, Command::GetTemp, Some(&[sensor]))?;
        let temp = u16::from_be_bytes([out[1], out[2]]) as f32 / 100.0;
        debug!("temp: sensor {sensor} temperature {temp:.02}");
        Ok(temp)
    }

    /// Sets the fan duty cycle (speed) for a specific fan.
    fn set_fan_duty(&self, fan: u8, duty: u8) -> BuccaneerResult<()> {
        let mut inner = self.inner.lock().unwrap();
        let fans_len = inner.fans.len();
        if fan >= fans_len as u8 {
            return Err(BuccaneerError::IndexOutOfBounds {
                name: "fan",
                index: fan as usize,
                len: fans_len,
            });
        }

        Self::send_command(&mut inner.cooler, Command::SetFanDuty, Some(&[fan, duty]))?;
        debug!("set fan: {fan} {duty}");
        Ok(())
    }
}

// Clone is safe and cheap for CommanderPro since it only copies the Arc pointer.
impl<C: Cooler> Clone for CommanderPro<C> {
    fn clone(&self) -> Self {
        CommanderPro {
            inner: self.inner.clone(),
        }
    }
}

/// An implementation of the `Sensor` trait for a Commander Pro's temperature sensor and associated fans.
pub struct CommanderSensor<C: Cooler> {
    commander: CommanderPro<C>,
    temp_sensor: u8,
    fans: Vec<u8>,
}

impl<C: Cooler + 'static> Sensor for CommanderSensor<C> {
    /// Retrieves the temperature from the Commander Pro sensor this `CommanderSensor` is configured for.
    fn get_temperature(&mut self) -> BuccaneerResult<f32> {
        self.commander.get_temperature(self.temp_sensor)
    }

    /// Sets the fan duty cycle for all fans associated with this `CommanderSensor`.
    fn set_fan_duty(&mut self, duty: u8) -> BuccaneerResult<()> {
        self.fans
            .iter()
            .map(|fan| self.commander.set_fan_duty(*fan, duty))
            .collect::<Result<Vec<_>, _>>()
            .map(|_| ())
    }

    /// Retrieves a formatted status string for the Commander Pro's temperatures and fan speeds.
    fn get_status(&mut self) -> String {
        let (active_sensors, active_fans, temp_labels, fan_labels, fw_version, boot_loader) = {
            let inner = self.commander.inner.lock().unwrap();
            (
                inner.sensors.clone(),
                inner.fans.clone(),
                inner.temp_labels.clone(),
                inner.fan_labels.clone(),
                inner.fw_version.clone(),
                inner.boot_loader.clone(),
            )
        };

        let mut status_lines = Vec::new();

        for (idx, &active) in active_sensors.iter().enumerate() {
            if active {
                let sensor_idx = idx as u8;
                if let Ok(temp) = self.commander.get_temperature(sensor_idx) {
                    let label = temp_labels.get(&sensor_idx).map(|s| s.as_str());
                    status_lines.push(format!(
                        "{}: {:.02} °C",
                        label.unwrap_or(&format!("Temp {}", sensor_idx)),
                        temp
                    ));
                }
            }
        }

        for (idx, &mode) in active_fans.iter().enumerate() {
            if mode != FanMode::Off {
                let fan_idx = idx as u8;
                if let Ok(speed) = self.commander.get_fan_speed(fan_idx) {
                    let label = fan_labels.get(&fan_idx).map(|s| s.as_str());
                    status_lines.push(format!(
                        "{}: {}",
                        label.unwrap_or(&format!("Fan {}", fan_idx)),
                        speed
                    ));
                }
            }
        }

        status_lines.push(format!("Fw: {}", fw_version));
        status_lines.push(format!("Boot: {}", boot_loader));

        status_lines.join("\n")
    }

    fn get_all_temperatures(&mut self) -> BuccaneerResult<HashMap<String, f32>> {
        let (active_sensors, temp_labels) = {
            let inner = self.commander.inner.lock().unwrap();
            (inner.sensors.clone(), inner.temp_labels.clone())
        };

        let mut map = HashMap::new();
        for (idx, &active) in active_sensors.iter().enumerate() {
            if active {
                let sensor_idx = idx as u8;
                if let Ok(temp) = self.commander.get_temperature(sensor_idx) {
                    // Faulty sensor check: only report if > 0.0
                    if temp > 0.0 {
                        let label = temp_labels
                            .get(&sensor_idx)
                            .map(|s| s.clone())
                            .unwrap_or_else(|| format!("Temp {}", sensor_idx));
                        map.insert(label, temp);
                    }
                }
            }
        }
        Ok(map)
    }
}

/// A mock implementation of a Commander Pro device for testing.
pub struct MockCommanderDevice {
    response: Vec<u8>,
    temp: u16,
    fans: [u16; 6],
    change_high: u8,
    change_low: u8,
}

impl MockCommanderDevice {
    pub fn new(temp: u16, change_high: u8, change_low: u8) -> Self {
        Self {
            response: vec![],
            temp,
            fans: [0u16; 6],
            change_high,
            change_low,
        }
    }
}

impl Cooler for MockCommanderDevice {
    fn set_blocking_mode(&self, _: bool) -> BuccaneerResult<()> {
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> BuccaneerResult<usize> {
        buf[0..self.response.len()].copy_from_slice(&self.response);
        let len = self.response.len();
        self.response.clear();
        Ok(len)
    }

    fn write(&mut self, data: &[u8]) -> BuccaneerResult<()> {
        self.response = match Command::try_from(data[1])? {
            Command::GetFirmware => vec![0, 1, 2, 3],
            Command::GetBootloader => vec![0, 3, 4],
            Command::GetTempConfig => vec![0, 1, 1, 1, 1, 0, 0, 0],
            Command::GetFanModes => vec![0, 2, 2, 2, 0, 1, 1, 0, 0, 0],

            Command::GetFanRpm => {
                let fan = data[2] as usize;
                if fan >= self.fans.len() {
                    return Err(BuccaneerError::IndexOutOfBounds {
                        name: "fan",
                        index: fan,
                        len: self.fans.len(),
                    });
                }
                let mut buf = vec![0u8; REPORT_LENGTH];
                buf[1..3].copy_from_slice(&self.fans[fan].to_be_bytes());
                buf
            }
            Command::GetTemp => {
                let mut buf = vec![0u8; REPORT_LENGTH];
                buf[1..3].copy_from_slice(&self.temp.to_be_bytes());
                buf
            }
            Command::SetFanDuty => {
                const MAX_FAN_SPEED: u16 = 1000;
                let fan = data[2] as usize;
                let duty = data[3];
                if duty > 100 {
                    return Err(BuccaneerError::Protocol(format!(
                        "Invalid duty cycle: {}",
                        duty
                    )));
                }
                if fan >= self.fans.len() {
                    return Err(BuccaneerError::IndexOutOfBounds {
                        name: "fan",
                        index: fan,
                        len: self.fans.len(),
                    });
                }
                self.fans[fan] = duty as u16 * (MAX_FAN_SPEED / 100);

                if duty > self.change_high {
                    self.temp -= 100 + ((duty - self.change_high) / 10) as u16;
                }
                if duty < self.change_low {
                    self.temp += 100;
                }

                vec![]
            }
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::commander_pro::*;

    #[test]
    fn test_init() {
        let commander = CommanderPro::new(
            MockCommanderDevice::new(4000, 60, 40),
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
        );
        assert!(commander.is_ok());

        let commander = commander.unwrap();
        let inner = commander.inner.lock().unwrap();
        assert_eq!(inner.fw_version, String::from("1.2.3"));
        assert_eq!(inner.boot_loader, String::from("3.4"));
        assert_eq!(inner.sensors, vec![true, true, true, true]);
        assert_eq!(
            inner.fans,
            vec![
                FanMode::Pwm,
                FanMode::Pwm,
                FanMode::Pwm,
                FanMode::Off,
                FanMode::Dc,
                FanMode::Dc
            ]
        );
    }

    #[test]
    fn test_get_temp() {
        let commander = CommanderPro::new(
            MockCommanderDevice::new(2580, 60, 40),
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
        )
        .unwrap();
        assert_eq!(commander.get_temperature(0).unwrap(), 25.8);
    }

    #[test]
    fn test_get_fan() {
        let mut cooler = MockCommanderDevice::new(4000, 60, 40);
        cooler.fans[1] = 50;
        let commander = CommanderPro::new(
            cooler,
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
        )
        .unwrap();
        commander.set_fan_duty(1, 50).unwrap();
        assert_eq!(commander.get_fan_speed(1).unwrap(), 500);
    }

    #[test]
    fn test_set_fan() {
        let commander = CommanderPro::new(
            MockCommanderDevice::new(4000, 60, 40),
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
        )
        .unwrap();
        assert!(commander.set_fan_duty(1, 20).is_ok());
    }
}
