use crate::cooler::{
    Cooler, CoolingDevice, DeviceSnapshot, FanDuty, REPORT_LENGTH, parse_channel_labels,
};
use crate::error::{BuccaneerError, BuccaneerResult};
use log::debug;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy)]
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

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum FanMode {
    Off = 0,
    Dc = 1,
    Pwm = 2,
}

/// Represents a Corsair Commander Pro device.
#[derive(Debug)]
pub(crate) struct CommanderPro<C: Cooler> {
    cooler: C,
    #[allow(dead_code)]
    fw_version: String,
    #[allow(dead_code)]
    boot_loader: String,
    sensors: Vec<bool>,
    fans: Vec<FanMode>,
    temp_labels: HashMap<u8, String>,
    fan_labels: HashMap<u8, String>,
}

impl<C: Cooler> CommanderPro<C> {
    /// Sends a command to the Commander Pro and returns the bytes read from the response report.
    fn send_command(
        cooler: &mut C,
        command: Command,
        data: Option<&[u8]>,
    ) -> BuccaneerResult<Vec<u8>> {
        cooler.clear_enqueued_reports()?;

        let mut buf = [0u8; REPORT_LENGTH + 1];
        buf[0] = 0x00; // Report ID
        buf[1] = command as u8;
        if let Some(payload) = data {
            if payload.len() > REPORT_LENGTH - 1 {
                return Err(BuccaneerError::Protocol(format!(
                    "Commander Pro payload too large: {} bytes",
                    payload.len()
                )));
            }
            buf[2..2 + payload.len()].copy_from_slice(payload);
        }

        cooler.write(&buf[..])?;

        let mut output = vec![0u8; REPORT_LENGTH];
        let read_bytes = cooler.read(&mut output[..])?;
        output.truncate(read_bytes);
        if read_bytes == 0 {
            debug!("Short read for Commander Pro command {:?}", command);
        }
        Ok(output)
    }

    fn send_command_min_len(
        cooler: &mut C,
        command: Command,
        data: Option<&[u8]>,
        min_len: usize,
    ) -> BuccaneerResult<Vec<u8>> {
        let out = Self::send_command(cooler, command, data)?;
        if out.len() < min_len {
            return Err(BuccaneerError::Protocol(format!(
                "Short read from Commander Pro for {:?}: expected >= {} bytes, got {}",
                command,
                min_len,
                out.len()
            )));
        }
        Ok(out)
    }

    /// Creates a new `CommanderPro` instance and probes firmware, sensors, and fan modes.
    pub(crate) fn new(
        mut cooler: C,
        temp_labels: HashMap<String, String>,
        fan_labels: HashMap<String, String>,
    ) -> BuccaneerResult<Self> {
        cooler.set_blocking_mode(false)?;

        let fw_raw = Self::send_command_min_len(&mut cooler, Command::GetFirmware, None, 4)?;
        let fw_version = format!("{}.{}.{}", fw_raw[1], fw_raw[2], fw_raw[3]);

        let bl_raw = Self::send_command_min_len(&mut cooler, Command::GetBootloader, None, 3)?;
        let boot_loader = format!("{}.{}", bl_raw[1], bl_raw[2]);

        let sensor_raw = Self::send_command_min_len(&mut cooler, Command::GetTempConfig, None, 5)?;
        let sensors = sensor_raw[1..5].iter().map(|&s| s != 0).collect();

        let fan_raw = Self::send_command_min_len(&mut cooler, Command::GetFanModes, None, 7)?;
        let fans = fan_raw[1..7]
            .iter()
            .map(|&f| match f {
                1 => FanMode::Dc,
                2 => FanMode::Pwm,
                _ => FanMode::Off,
            })
            .collect();

        Ok(Self {
            cooler,
            fw_version,
            boot_loader,
            sensors,
            fans,
            temp_labels: parse_channel_labels(temp_labels),
            fan_labels: parse_channel_labels(fan_labels),
        })
    }

    /// Retrieves the current RPM of a specific fan channel.
    pub(crate) fn get_fan_speed(&mut self, fan: u8) -> BuccaneerResult<u16> {
        let idx = usize::from(fan);
        if idx >= self.fans.len() {
            return Err(BuccaneerError::IndexOutOfBounds {
                name: "fan",
                index: idx,
                len: self.fans.len(),
            });
        }

        let out =
            Self::send_command_min_len(&mut self.cooler, Command::GetFanRpm, Some(&[fan]), 3)?;
        let rpm = u16::from_be_bytes([out[1], out[2]]);
        debug!("fan: {fan} {rpm}");
        Ok(rpm)
    }

    /// Retrieves the current temperature from a specific sensor channel.
    pub(crate) fn get_temperature(&mut self, sensor: u8) -> BuccaneerResult<f32> {
        let idx = usize::from(sensor);
        if idx >= self.sensors.len() {
            return Err(BuccaneerError::IndexOutOfBounds {
                name: "sensor",
                index: idx,
                len: self.sensors.len(),
            });
        }

        let out =
            Self::send_command_min_len(&mut self.cooler, Command::GetTemp, Some(&[sensor]), 3)?;
        let temp = f32::from(u16::from_be_bytes([out[1], out[2]])) / 100.0;
        debug!("temp: sensor {sensor} temperature {temp:.02}");
        Ok(temp)
    }

    /// Sets the fan duty cycle (speed) for a specific fan channel.
    fn set_fan_duty(&mut self, fan: u8, duty: u8) -> BuccaneerResult<()> {
        let idx = usize::from(fan);
        if idx >= self.fans.len() {
            return Err(BuccaneerError::IndexOutOfBounds {
                name: "fan",
                index: idx,
                len: self.fans.len(),
            });
        }

        Self::send_command(&mut self.cooler, Command::SetFanDuty, Some(&[fan, duty]))?;
        debug!("set fan: {fan} {duty}");
        Ok(())
    }

    fn temp_label(&self, sensor_idx: u8) -> String {
        self.temp_labels
            .get(&sensor_idx)
            .cloned()
            .unwrap_or_else(|| format!("Temp {sensor_idx}"))
    }

    fn fan_label(&self, fan_idx: u8) -> String {
        self.fan_labels
            .get(&fan_idx)
            .cloned()
            .unwrap_or_else(|| format!("Fan {fan_idx}"))
    }
}

impl<C: Cooler> CoolingDevice for CommanderPro<C> {
    fn read_snapshot(&mut self) -> BuccaneerResult<DeviceSnapshot> {
        let mut temperatures = HashMap::new();
        for idx in 0..self.sensors.len() {
            if self.sensors[idx] {
                let sensor_idx = idx as u8;
                if let Ok(temp) = self.get_temperature(sensor_idx)
                    && temp > 0.0
                {
                    temperatures.insert(self.temp_label(sensor_idx), temp);
                }
            }
        }

        let mut fan_rpms = HashMap::new();
        for idx in 0..self.fans.len() {
            if self.fans[idx] != FanMode::Off {
                let fan_idx = idx as u8;
                if let Ok(speed) = self.get_fan_speed(fan_idx) {
                    fan_rpms.insert(self.fan_label(fan_idx), speed);
                }
            }
        }

        Ok(DeviceSnapshot {
            temperatures,
            fan_rpms,
        })
    }

    fn apply_duties(&mut self, duties: &HashMap<String, FanDuty>) -> BuccaneerResult<()> {
        for idx in 0..self.fans.len() {
            if self.fans[idx] != FanMode::Off {
                let fan_idx = idx as u8;
                let label = self.fan_label(fan_idx);
                let duty_opt = duties
                    .get(&label)
                    .or_else(|| duties.get(&fan_idx.to_string()));
                if let Some(duty) = duty_opt {
                    self.set_fan_duty(fan_idx, duty.value())?;
                }
            }
        }
        Ok(())
    }
}

/// A mock implementation of a Commander Pro device for testing and simulation.
pub(crate) struct MockCommanderDevice {
    response: Vec<u8>,
    temp: u16,
    fans: [u16; 6],
    change_high: u8,
    change_low: u8,
}

impl MockCommanderDevice {
    pub(crate) fn new(temp: u16, change_high: u8, change_low: u8) -> Self {
        Self {
            response: Vec::new(),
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
        let len = self.response.len().min(buf.len());
        buf[..len].copy_from_slice(&self.response[..len]);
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
                let fan = usize::from(data[2]);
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
                let fan = usize::from(data[2]);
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
                self.fans[fan] = u16::from(duty) * (MAX_FAN_SPEED / 100);

                if duty > self.change_high {
                    let drop = 100 + u16::from((duty - self.change_high) / 10);
                    self.temp = self.temp.saturating_sub(drop);
                }
                if duty < self.change_low {
                    self.temp = self.temp.saturating_add(100);
                }

                Vec::new()
            }
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ShortReadCooler;
    impl Cooler for ShortReadCooler {
        fn set_blocking_mode(&self, _: bool) -> BuccaneerResult<()> {
            Ok(())
        }
        fn read(&mut self, _: &mut [u8]) -> BuccaneerResult<usize> {
            Ok(0)
        }
        fn write(&mut self, _: &[u8]) -> BuccaneerResult<()> {
            Ok(())
        }
    }

    #[test]
    fn test_init() {
        let commander = CommanderPro::new(
            MockCommanderDevice::new(4000, 60, 40),
            HashMap::new(),
            HashMap::new(),
        )
        .unwrap();

        assert_eq!(commander.fw_version, "1.2.3");
        assert_eq!(commander.boot_loader, "3.4");
        assert_eq!(commander.sensors, vec![true, true, true, true]);
        assert_eq!(
            commander.fans,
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
    fn test_short_read_fails_init() {
        assert!(CommanderPro::new(ShortReadCooler, HashMap::new(), HashMap::new()).is_err());
    }

    #[test]
    fn test_get_temp() {
        let mut commander = CommanderPro::new(
            MockCommanderDevice::new(2580, 60, 40),
            HashMap::new(),
            HashMap::new(),
        )
        .unwrap();
        assert_eq!(commander.get_temperature(0).unwrap(), 25.8);
    }

    #[test]
    fn test_get_fan() {
        let mut cooler = MockCommanderDevice::new(4000, 60, 40);
        cooler.fans[1] = 50;
        let mut commander = CommanderPro::new(cooler, HashMap::new(), HashMap::new()).unwrap();
        commander.set_fan_duty(1, 50).unwrap();
        assert_eq!(commander.get_fan_speed(1).unwrap(), 500);
    }

    #[test]
    fn test_set_fan_and_no_temp_underflow() {
        let mut commander = CommanderPro::new(
            MockCommanderDevice::new(50, 60, 40),
            HashMap::new(),
            HashMap::new(),
        )
        .unwrap();
        commander.set_fan_duty(1, 100).unwrap();
        assert_eq!(commander.get_temperature(0).unwrap(), 0.0);
    }
}
