use log::debug;
use std::collections::HashMap;
use std::{cell::RefCell, rc::Rc};

use crate::cooler::{Cooler, Sensor, REPORT_LENGTH};

#[derive(Debug)]
#[repr(u8)]
enum Command {
    GetFirmware = 0x02,
    GetBootloader = 0x06,

    GetTempConfig = 0x10,
    GetTemp = 0x11,
    // GetVolts = 0x12,
    GetFanModes = 0x20,
    GetFanRpm = 0x21,
    SetFanDuty = 0x23,
    // SetFanProfile = 0x25,
    // SetFanMode = 0x28,

    // ResetLedChannel = 0x37,
    // BeginLedEffect = 0x34,
    // SetLedChannelState = 0x38,
    // LedEffect = 0x35,
    // LedCommit = 0x33,
}

impl TryFrom<u8> for Command {
    type Error = String;
    /// Tries to convert a `u8` value into a `Command` enum variant.
    ///
    /// # Arguments
    /// * `value` - The `u8` byte representing the command.
    ///
    /// # Returns
    /// A `Result` containing the `Command` variant, or an error string if the value is invalid.
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Ok(match value {
            0x02 => Command::GetFirmware,
            0x06 => Command::GetBootloader,
            0x10 => Command::GetTempConfig,
            0x11 => Command::GetTemp,
            0x20 => Command::GetFanModes,
            0x21 => Command::GetFanRpm,
            0x23 => Command::SetFanDuty,
            _ => return Err("invalid value".to_string()),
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
    inner: Rc<RefCell<InnerCommanderPro<C>>>,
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
    ///
    /// # Arguments
    /// * `cooler` - A mutable reference to the underlying `Cooler` device.
    /// * `command` - The `Command` to send.
    /// * `data` - Optional additional data bytes to include in the command packet.
    ///
    /// # Returns
    /// A `Result` containing the response bytes, or an error string if the operation fails.
    fn send_command(
        cooler: &mut C,
        command: Command,
        data: Option<&[u8]>,
    ) -> Result<Vec<u8>, String> {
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

    /// Creates a new `CommanderPro` instance, initializing it by reading firmware, bootloader,
    /// sensor configurations, and fan modes from the device.
    ///
    /// # Arguments
    /// * `cooler` - The underlying `Cooler` device to interact with.
    ///
    /// # Returns
    /// A `Result` containing the initialized `CommanderPro` instance, or an error string if initialization fails.
    pub fn new(
        mut cooler: C,
        temp_labels: HashMap<String, String>,
        fan_labels: HashMap<String, String>,
    ) -> Result<Self, String> {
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
            inner: Rc::new(RefCell::new(InnerCommanderPro {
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

    /// Returns the number of temperature sensors detected on the Commander Pro.
    ///
    /// # Returns
    /// The number of available sensors.
    #[allow(dead_code)]
    pub fn sensors(&self) -> usize {
        self.inner.borrow_mut().sensors.len()
    }

    /// Returns the number of fan channels detected on the Commander Pro.
    ///
    /// # Returns
    /// The number of available fan channels.
    #[allow(dead_code)]
    pub fn fans(&self) -> usize {
        self.inner.borrow_mut().fans.len()
    }

    /// Creates a `CommanderSensor` instance configured to read temperature from a specific sensor
    /// and control a specified set of fans.
    ///
    /// # Arguments
    /// * `sensor` - The index of the temperature sensor to use (0-indexed).
    /// * `fans` - A vector of fan indices to control.
    ///
    /// # Returns
    /// A boxed `Sensor` trait object.
    pub fn get_sensor(&self, sensor: u8, fans: Vec<u8>) -> Box<dyn Sensor> {
        Box::new(CommanderSensor {
            commander: CommanderPro {
                inner: self.inner.clone(),
            },
            temp_sensor: sensor,
            fans,
        })
    }

    /// Retrieves the current RPM (Revolutions Per Minute) of a specific fan.
    ///
    /// # Arguments
    /// * `fan` - The index of the fan to query (0-indexed).
    ///
    /// # Panics
    /// If `fan` is out of bounds for the number of available fans.
    ///
    /// # Returns
    /// A `Result` containing the fan speed in RPM as a `u16`, or an error string if the reading fails.
    pub fn get_fan_speed(&self, fan: u8) -> Result<u16, String> {
        assert!(fan < self.inner.borrow_mut().fans.len() as u8);
        let out = Self::send_command(
            &mut self.inner.borrow_mut().cooler,
            Command::GetFanRpm,
            Some(&[fan]),
        )?;
        let rpm = u16::from_be_bytes([out[1], out[2]]);
        debug!("fan: {fan} {rpm}");
        Ok(rpm)
    }

    /// Retrieves the current temperature from a specific sensor.
    ///
    /// # Arguments
    /// * `sensor` - The index of the temperature sensor to query (0-indexed).
    ///
    /// # Panics
    /// If `sensor` is out of bounds for the number of available sensors.
    ///
    /// # Returns
    /// A `Result` containing the temperature as an `f32`, or an error string if the reading fails.
    pub fn get_temperature(&self, sensor: u8) -> Result<f32, String> {
        assert!(sensor < self.inner.borrow_mut().sensors.len() as u8);

        let out = Self::send_command(
            &mut self.inner.borrow_mut().cooler,
            Command::GetTemp,
            Some(&[sensor]),
        )?;
        let temp = u16::from_be_bytes([out[1], out[2]]) as f32 / 100.0;
        debug!("temp: sensor {sensor} temperature {temp:.02}");
        Ok(temp)
    }

    /// Sets the fan duty cycle (speed) for a specific fan.
    ///
    /// # Arguments
    /// * `fan` - The index of the fan to control (0-indexed).
    /// * `duty` - The desired fan duty cycle as a percentage (0-100).
    ///
    /// # Panics
    /// If `fan` is out of bounds for the number of available fans.
    ///
    /// # Returns
    /// A `Result` indicating success or an error string if the operation fails.
    fn set_fan_duty(&self, fan: u8, duty: u8) -> Result<(), String> {
        assert!(fan < self.inner.borrow_mut().fans.len() as u8);
        Self::send_command(
            &mut self.inner.borrow_mut().cooler,
            Command::SetFanDuty,
            Some(&[fan, duty]),
        )?;
        debug!("set fan: {fan} {duty}");
        Ok(())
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
    ///
    /// # Returns
    /// A `Result` containing the temperature as an `f32`, or an error string if the reading fails.
    fn get_temperature(&mut self) -> Result<f32, String> {
        self.commander.get_temperature(self.temp_sensor)
    }

    /// Sets the fan duty cycle for all fans associated with this `CommanderSensor`.
    ///
    /// # Arguments
    /// * `duty` - The desired fan duty cycle as a percentage (0-100).
    ///
    /// # Returns
    /// A `Result` indicating success or an error string if the operation fails for any fan.
    fn set_fan_duty(&mut self, duty: u8) -> Result<(), String> {
        self.fans
            .iter()
            .map(|fan| self.commander.set_fan_duty(*fan, duty))
            .collect::<Result<Vec<_>, String>>()
            .map(|_| ())
    }

    /// Retrieves a formatted status string for the Commander Pro's temperatures and fan speeds.
    ///
    /// # Returns
    /// A `String` containing the status information.
    fn get_status(&mut self) -> String {
        let (active_sensors, active_fans, temp_labels, fan_labels, fw_version, boot_loader) = {
            let inner = self.commander.inner.borrow();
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
    /// Creates a new `MockCommanderDevice` instance.
    ///
    /// # Arguments
    /// * `temp` - Initial mock temperature in hundredths of a degree Celsius (e.g., 4000 for 40.00°C).
    /// * `change_high` - Duty cycle threshold above which temperature decreases.
    /// * `change_low` - Duty cycle threshold below which temperature increases.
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
    fn set_blocking_mode(&self, _: bool) -> Result<(), String> {
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        buf[0..self.response.len()].copy_from_slice(&self.response);
        let len = self.response.len();
        self.response.clear();
        Ok(len)
    }

    fn write(&mut self, data: &[u8]) -> Result<(), String> {
        self.response = match Command::try_from(data[1])? {
            Command::GetFirmware => vec![0, 1, 2, 3],
            Command::GetBootloader => vec![0, 3, 4],
            Command::GetTempConfig => vec![0, 1, 1, 1, 1, 0, 0, 0],
            Command::GetFanModes => vec![0, 2, 2, 2, 0, 1, 1, 0, 0, 0],

            Command::GetFanRpm => {
                let fan = data[2] as usize;
                assert!(fan < self.fans.len());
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
                assert!(duty <= 100);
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
        assert_eq!(
            commander.inner.borrow_mut().fw_version,
            String::from("1.2.3")
        );
        assert_eq!(
            commander.inner.borrow_mut().boot_loader,
            String::from("3.4")
        );
        assert_eq!(
            commander.inner.borrow_mut().sensors,
            vec![true, true, true, true]
        );
        assert_eq!(
            commander.inner.borrow_mut().fans,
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
