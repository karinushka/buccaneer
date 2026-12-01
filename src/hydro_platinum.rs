use crate::cooler::{Cooler, CoolingDevice, DeviceSnapshot, FanDuty, REPORT_LENGTH};
use crate::error::{BuccaneerError, BuccaneerResult};
use log::debug;
use std::collections::HashMap;
use std::iter::Cycle;
use std::ops::RangeInclusive;

const WRITE_PREFIX: u8 = 0x3f;
const CMD_GET_STATUS: u8 = 0xff;
const CMD_SET_COOLING: u8 = 0x14;

const FAN_STATUS_OFFSETS: [usize; 3] = [14, 21, 28]; // [("Fan 1", 14), ("Fan 2", 21), ("Pump", 28)]

const FAN_MODE_OFFSETS: [usize; 2] = [0x08, 0x0e];
const FAN_DUTY_OFFSETS: [usize; 2] = [0x08 + 5, 0x0e + 5];

#[allow(dead_code)]
enum PumpMode {
    Quiet = 0,
    Balanced = 1,
    Extreme = 2,
}

#[allow(dead_code)]
enum FanMode {
    CustomProfile = 0,
    ExternalSensor = 1,
    FixedDuty = 2,
    FixedRpm = 4,
}

/// Represents a Corsair Hydro Platinum AIO cooler device.
pub(crate) struct HydroPlatinum<C: Cooler> {
    cooler: C,
    sequence: Cycle<RangeInclusive<u8>>,
    temperature: u16,
    fan_duty: [u8; 3],
    fan_speed: [u16; 3],
    temp_labels: HashMap<String, String>,
    fan_labels: HashMap<String, String>,
}

/// Calculates the CRC8 checksum for a slice of bytes using polynomial `0x07`.
fn calculate_crc8(data: &[u8]) -> u8 {
    const POLYNOMIAL: u8 = 0x07;
    let mut crc: u8 = 0x00;

    for &byte in data {
        crc ^= byte;
        for _ in 0..8 {
            if (crc & 0x80) != 0 {
                crc = (crc << 1) ^ POLYNOMIAL;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

impl<C: Cooler> HydroPlatinum<C> {
    /// Sends a command to the Hydro Platinum device and verifies the response CRC8.
    fn send_command(&mut self, command: u8, data: Option<&[u8]>) -> BuccaneerResult<Vec<u8>> {
        const START_AT: usize = 4;
        let mut buf = [0u8; REPORT_LENGTH + 1];
        buf[0] = 0x00; // Report ID
        buf[1] = WRITE_PREFIX;
        buf[2] = self.sequence.next().expect("cycle iterator is infinite") << 3;
        buf[3] = command;

        if let Some(payload) = data {
            let max_payload = buf.len() - START_AT - 1;
            if payload.len() > max_payload {
                return Err(BuccaneerError::Protocol(format!(
                    "Hydro Platinum payload too large: {} bytes",
                    payload.len()
                )));
            }
            buf[START_AT..START_AT + payload.len()].copy_from_slice(payload);
        }

        let last = buf.len() - 1;
        buf[last] = calculate_crc8(&buf[2..last]);

        self.cooler.clear_enqueued_reports()?;
        self.cooler.write(&buf[..])?;

        let mut output = vec![0u8; REPORT_LENGTH];
        if self.cooler.read(&mut output[..])? == 0 {
            debug!("Short read!");
            return Ok(Vec::new());
        }
        let crc = calculate_crc8(&output[1..output.len() - 1]);
        let expected = output[output.len() - 1];
        if crc != expected {
            return Err(BuccaneerError::CrcMismatch {
                expected,
                actual: crc,
            });
        }
        Ok(output)
    }

    /// Creates a new `HydroPlatinum` instance.
    pub(crate) fn new(
        cooler: C,
        temp_labels: HashMap<String, String>,
        fan_labels: HashMap<String, String>,
    ) -> BuccaneerResult<Self> {
        cooler.set_blocking_mode(false)?;

        Ok(Self {
            cooler,
            sequence: (1..=31).cycle(),
            temperature: 0,
            fan_duty: [0; 3],
            fan_speed: [0; 3],
            temp_labels,
            fan_labels,
        })
    }

    /// Retrieves the current liquid temperature and refreshes cached fan duties and RPMs.
    pub(crate) fn get_temperature(&mut self) -> BuccaneerResult<f32> {
        let out = self.send_command(CMD_GET_STATUS, None)?;
        if out.is_empty() {
            return Err(BuccaneerError::Protocol(
                "Empty status response".to_string(),
            ));
        }
        self.temperature = u16::from(out[8]) * 100 + u16::from(out[7]) * 100 / 255;

        for (idx, offset) in FAN_STATUS_OFFSETS.into_iter().enumerate() {
            self.fan_duty[idx] = (u16::from(out[offset]) * 100 / 255) as u8;
            self.fan_speed[idx] = u16::from_le_bytes([out[offset + 1], out[offset + 2]]);
        }

        Ok(f32::from(self.temperature) / 100.0)
    }

    /// Sets independent fan duty cycles for `[fan1, fan2]` in a single cooling report.
    pub(crate) fn set_fan_duties(&mut self, duties: [u8; 2]) -> BuccaneerResult<()> {
        const SET_COOLING_DATA_LENGTH: usize = REPORT_LENGTH - 4;
        const SET_COOLING_DATA_PREFIX: [u8; 8] = [0x0, 0xff, 0x5, 0xff, 0xff, 0xff, 0xff, 0xff];
        const PUMP_MODE_OFFSET: usize = 0x14;
        const PROFILE_LENGTH_OFFSET: usize = 0x1a;
        const PROFILE_LENGTH: u8 = 7;

        let mut data = [0u8; SET_COOLING_DATA_LENGTH];
        data[..SET_COOLING_DATA_PREFIX.len()].copy_from_slice(&SET_COOLING_DATA_PREFIX);
        data[PROFILE_LENGTH_OFFSET] = PROFILE_LENGTH;

        for (idx, (offset, mode)) in FAN_DUTY_OFFSETS
            .into_iter()
            .zip(FAN_MODE_OFFSETS)
            .enumerate()
        {
            let clamped = duties[idx].min(100);
            let ratio = (u16::from(clamped) * 255 / 100) as u8;
            debug!("set_fan_duty[{}]: {}% ({})", idx, clamped, ratio);
            data[offset] = ratio;
            data[mode] = FanMode::FixedDuty as u8;
            self.fan_duty[idx] = clamped;
        }
        data[PUMP_MODE_OFFSET] = PumpMode::Balanced as u8;

        self.send_command(CMD_SET_COOLING, Some(&data))?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_fan_duty(&mut self, duty: u8) -> BuccaneerResult<()> {
        self.set_fan_duties([duty, duty])
    }

    #[cfg(test)]
    pub(crate) fn get_fan_duty(&self) -> Vec<u8> {
        self.fan_duty.to_vec()
    }

    #[cfg(test)]
    pub(crate) fn get_fan_speed(&self) -> Vec<u16> {
        self.fan_speed.to_vec()
    }

    fn fan_label<'a>(&'a self, key: &str, default: &'a str) -> &'a str {
        self.fan_labels
            .get(key)
            .map(String::as_str)
            .unwrap_or(default)
    }
}

impl<C: Cooler> CoolingDevice for HydroPlatinum<C> {
    fn read_snapshot(&mut self) -> BuccaneerResult<DeviceSnapshot> {
        let temp_val = self.get_temperature()?;
        let temp_label = self
            .temp_labels
            .get("temp")
            .cloned()
            .unwrap_or_else(|| "Liquid".to_string());
        let temperatures = HashMap::from([(temp_label, temp_val)]);

        let fan_rpms = HashMap::from([
            (
                self.fan_label("fan1", "Top Fan").to_string(),
                self.fan_speed[0],
            ),
            (
                self.fan_label("fan2", "Bottom Fan").to_string(),
                self.fan_speed[1],
            ),
            (
                self.fan_label("pump", "Pump").to_string(),
                self.fan_speed[2],
            ),
        ]);

        Ok(DeviceSnapshot {
            temperatures,
            fan_rpms,
        })
    }

    fn apply_duties(&mut self, duties: &HashMap<String, FanDuty>) -> BuccaneerResult<()> {
        let fan1 = duties
            .get(self.fan_label("fan1", "Top Fan"))
            .or_else(|| duties.get("fan1"))
            .map(FanDuty::value);
        let fan2 = duties
            .get(self.fan_label("fan2", "Bottom Fan"))
            .or_else(|| duties.get("fan2"))
            .map(FanDuty::value);

        if fan1.is_none() && fan2.is_none() {
            return Ok(());
        }

        let target = [
            fan1.unwrap_or(self.fan_duty[0]),
            fan2.unwrap_or(self.fan_duty[1]),
        ];
        self.set_fan_duties(target)
    }
}

pub(crate) struct MockHydroDevice {
    response: Vec<u8>,
    temp: u16,
    fans: [u8; 3],
    change_high: u8,
    change_low: u8,
}

impl MockHydroDevice {
    pub(crate) fn new(temp: u16, change_high: u8, change_low: u8) -> Self {
        Self {
            response: Vec::new(),
            temp,
            fans: [0u8; 3],
            change_high,
            change_low,
        }
    }
}

impl Cooler for MockHydroDevice {
    fn set_blocking_mode(&self, _: bool) -> BuccaneerResult<()> {
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> BuccaneerResult<usize> {
        let len = self.response.len().min(buf.len());
        buf[..len].copy_from_slice(&self.response[..len]);
        if len >= 2 {
            let crc = calculate_crc8(&buf[1..len - 1]);
            buf[len - 1] = crc;
        }
        self.response.clear();
        Ok(len)
    }

    fn write(&mut self, data: &[u8]) -> BuccaneerResult<()> {
        const MAX_FAN_SPEED: u16 = 2000;

        self.response = match data[3] {
            CMD_GET_STATUS => {
                let mut out = vec![0u8; REPORT_LENGTH];
                out[8] = (self.temp / 100) as u8;
                out[7] = ((self.temp % 100) * 255 / 100) as u8;

                for (idx, offset) in FAN_STATUS_OFFSETS.into_iter().enumerate() {
                    let fan_speed = MAX_FAN_SPEED / 100 * u16::from(self.fans[idx]);
                    out[offset] = (u16::from(self.fans[idx]) * 255 / 100) as u8;
                    out[offset + 1..offset + 3].copy_from_slice(&fan_speed.to_le_bytes());
                }
                out
            }
            CMD_SET_COOLING => {
                for (idx, offset) in FAN_DUTY_OFFSETS.into_iter().enumerate() {
                    self.fans[idx] = (u16::from(data[offset + 4]) * 100 / 255) as u8;
                }
                let duty = (u16::from(self.fans[0]) + u16::from(self.fans[1])) / 2;
                let duty = duty as u8;
                if duty > self.change_high {
                    let drop = 100 + u16::from((duty - self.change_high) / 10);
                    self.temp = self.temp.saturating_sub(drop);
                }
                if duty < self.change_low {
                    self.temp = self.temp.saturating_add(100);
                }
                Vec::new()
            }
            other => {
                return Err(BuccaneerError::Protocol(format!(
                    "unknown command: {:?}",
                    other
                )));
            }
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_temp() {
        let mut mock_device = MockHydroDevice::new(3050, 60, 40);
        mock_device.fans = [10, 20, 30];
        let mut hydro = HydroPlatinum::new(mock_device, HashMap::new(), HashMap::new()).unwrap();

        assert_eq!(hydro.get_temperature().unwrap(), 30.49);
        assert_eq!(hydro.get_fan_speed(), vec![200, 400, 600]);
        assert_eq!(hydro.get_fan_duty(), vec![9, 20, 29]);
    }

    #[test]
    fn test_set_temp() {
        let mut mock_device = MockHydroDevice::new(3050, 60, 40);
        mock_device.fans = [10, 20, 30];
        let mut hydro = HydroPlatinum::new(mock_device, HashMap::new(), HashMap::new()).unwrap();
        hydro.set_fan_duty(50).unwrap();
        hydro.get_temperature().unwrap();

        assert_eq!(hydro.get_fan_duty(), vec![48, 48, 29]);
    }

    #[test]
    fn test_apply_independent_fan_duties() {
        let mock_device = MockHydroDevice::new(50, 60, 40);
        let mut hydro = HydroPlatinum::new(mock_device, HashMap::new(), HashMap::new()).unwrap();
        let duties = HashMap::from([
            ("Top Fan".to_string(), FanDuty::new(40).unwrap()),
            ("Bottom Fan".to_string(), FanDuty::new(90).unwrap()),
        ]);
        hydro.apply_duties(&duties).unwrap();
        // Temp starts at 50 (0.50 C); average duty > 60 triggers cooling without underflow.
        assert_eq!(hydro.get_temperature().unwrap(), 0.0);
        let fan_duties = hydro.get_fan_duty();
        assert_ne!(fan_duties[0], fan_duties[1]);
        assert!(fan_duties[1] > fan_duties[0]);
    }
}
