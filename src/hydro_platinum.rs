use log::debug;
use std::collections::HashMap;
use std::iter::Cycle;
use std::ops::RangeInclusive;

use crate::cooler::{Cooler, CoolingDevice, DeviceSnapshot, FanDuty, REPORT_LENGTH};
use crate::error::{BuccaneerError, BuccaneerResult};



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
pub struct HydroPlatinum<C: Cooler> {
    cooler: C,
    sequence: Cycle<RangeInclusive<u8>>,
    temperature: u16,
    fan_duty: [u8; 3],
    fan_speed: [u16; 3],
    temp_labels: HashMap<String, String>,
    fan_labels: HashMap<String, String>,
}

/// Calculates the CRC8 checksum for a given slice of bytes using a specific polynomial.
fn calculate_crc8(data: &[u8]) -> u8 {
    const POLYNOMIAL: u8 = 0x07;
    let mut crc: u8 = 0x00; // Initial value

    for &byte in data {
        crc ^= byte; // XOR current CRC with the data byte

        for _ in 0..8 {
            // Process each bit of the byte
            if (crc & 0x80) != 0 {
                // If MSB is 1
                crc = (crc << 1) ^ POLYNOMIAL;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

impl<C: Cooler + 'static> HydroPlatinum<C> {
    /// Sends a command to the Hydro Platinum device and reads its response.
    fn send_command(&mut self, command: u8, data: Option<&[u8]>) -> BuccaneerResult<Vec<u8>> {
        let mut buf = [0u8; REPORT_LENGTH + 1];
        buf[0] = 0x00; // Report ID (or 0)
        buf[1] = WRITE_PREFIX;
        buf[2] = self.sequence.next().unwrap() << 3;
        buf[3] = command;
        let start_at = 4;

        if let Some(data) = data {
            buf[start_at..start_at + data.len()].copy_from_slice(data);
        }

        buf[buf.len() - 1] = calculate_crc8(&buf[2..buf.len() - 1]);

        self.cooler.clear_enqueued_reports()?;
        self.cooler.write(&buf[..])?;

        let mut output = vec![0u8; REPORT_LENGTH];
        if 0 == self.cooler.read(&mut output[..])? {
            debug!("Short read!");
            return Ok(vec![]);
        }
        let crc = calculate_crc8(&output[1..output.len() - 1]);
        if crc != output[output.len() - 1] {
            return Err(BuccaneerError::CrcMismatch {
                expected: output[output.len() - 1],
                actual: crc,
            });
        }
        Ok(output)
    }

    /// Creates a new `HydroPlatinum` instance.
    pub fn new(
        cooler: C,
        temp_labels: HashMap<String, String>,
        fan_labels: HashMap<String, String>,
    ) -> BuccaneerResult<Self> {
        cooler.set_blocking_mode(false)?;

        Ok(HydroPlatinum {
            cooler,
            sequence: (1..=31).cycle(),
            temperature: 0,
            fan_duty: [0; 3],
            fan_speed: [0; 3],
            temp_labels,
            fan_labels,
        })
    }

    /// Retrieves the current fan duty cycles for all fans on the Hydro Platinum.
    #[allow(dead_code)]
    pub fn get_fan_duty(&self) -> BuccaneerResult<Vec<u8>> {
        Ok(self.fan_duty.as_slice().to_vec())
    }

    /// Retrieves the current fan speeds (RPM) for all fans on the Hydro Platinum.
    #[allow(dead_code)]
    pub fn get_fan_speed(&self) -> BuccaneerResult<Vec<u16>> {
        Ok(self.fan_speed.as_slice().to_vec())
    }
}

impl<C: Cooler + 'static> HydroPlatinum<C> {
    /// Retrieves the current liquid temperature from the Hydro Platinum cooler.
    /// Also updates internal fan duty and speed states.
    pub fn get_temperature(&mut self) -> BuccaneerResult<f32> {
        let out = self.send_command(CMD_GET_STATUS, None)?;
        if out.is_empty() {
            return Err(BuccaneerError::Protocol(
                "Empty status response".to_string(),
            ));
        }
        self.temperature = out[8] as u16 * 100 + out[7] as u16 * 100 / 255;

        FAN_STATUS_OFFSETS
            .into_iter()
            .enumerate()
            .for_each(|(idx, offset)| {
                self.fan_duty[idx] = (out[offset] as u16 * 100 / 255) as u8;
                self.fan_speed[idx] = u16::from_le_bytes([out[offset + 1], out[offset + 2]])
            });

        Ok(self.temperature as f32 / 100.0)
    }

    /// Sets the fan duty cycle (speed) for all controllable fans on the Hydro Platinum.
    pub fn set_fan_duty(&mut self, duty: u8) -> BuccaneerResult<()> {
        const SET_COOLING_DATA_LENGTH: usize = REPORT_LENGTH - 4;
        const SET_COOLING_DATA_PREFIX: [u8; 8] = [0x0, 0xff, 0x5, 0xff, 0xff, 0xff, 0xff, 0xff];

        const PUMP_MODE_OFFSET: usize = 0x14;
        const PROFILE_LENGTH_OFFSET: usize = 0x1a;
        const PROFILE_LENGTH: u8 = 7;

        let mut data = [0u8; SET_COOLING_DATA_LENGTH];
        data[0..SET_COOLING_DATA_PREFIX.len()].copy_from_slice(&SET_COOLING_DATA_PREFIX);
        data[PROFILE_LENGTH_OFFSET] = PROFILE_LENGTH;

        let ratio = (duty as u16 * 255 / 100) as u8;
        debug!("set_fan_duty: {duty}% ({})", ratio);
        for (offset, mode) in FAN_DUTY_OFFSETS.into_iter().zip(FAN_MODE_OFFSETS) {
            data[offset] = ratio;
            data[mode] = FanMode::FixedDuty as u8;
        }
        data[PUMP_MODE_OFFSET] = PumpMode::Balanced as u8;

        self.send_command(CMD_SET_COOLING, Some(&data))?;

        Ok(())
    }
}

impl<C: Cooler + 'static> CoolingDevice for HydroPlatinum<C> {

    fn read_snapshot(&mut self) -> BuccaneerResult<DeviceSnapshot> {
        let temp_val = self.get_temperature()?;
        let mut temperatures = HashMap::new();
        let temp_label = self
            .temp_labels
            .get("temp")
            .cloned()
            .unwrap_or_else(|| "Liquid".to_string());
        temperatures.insert(temp_label, temp_val);

        let mut fan_rpms = HashMap::new();
        let fan1_label = self
            .fan_labels
            .get("fan1")
            .cloned()
            .unwrap_or_else(|| "Top Fan".to_string());
        let fan2_label = self
            .fan_labels
            .get("fan2")
            .cloned()
            .unwrap_or_else(|| "Bottom Fan".to_string());
        let pump_label = self
            .fan_labels
            .get("pump")
            .cloned()
            .unwrap_or_else(|| "Pump".to_string());

        fan_rpms.insert(fan1_label, self.fan_speed[0]);
        fan_rpms.insert(fan2_label, self.fan_speed[1]);
        fan_rpms.insert(pump_label, self.fan_speed[2]);

        Ok(DeviceSnapshot {
            temperatures,
            fan_rpms,
        })
    }

    fn apply_duties(&mut self, duties: &HashMap<String, FanDuty>) -> BuccaneerResult<()> {
        let max_duty = duties.values().map(|d| d.value()).max().unwrap_or(30);
        self.set_fan_duty(max_duty)?;
        Ok(())
    }
}

pub struct MockHydroDevice {

    response: Vec<u8>,
    temp: u16,
    fans: [u8; 3],
    change_high: u8,
    change_low: u8,
}

impl MockHydroDevice {
    pub fn new(temp: u16, change_high: u8, change_low: u8) -> Self {
        Self {
            response: vec![],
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
        buf[0..self.response.len()].copy_from_slice(&self.response);
        let crc = calculate_crc8(&buf[1..buf.len() - 1]);
        buf[buf.len() - 1] = crc;
        let len = self.response.len();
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

                FAN_STATUS_OFFSETS
                    .into_iter()
                    .enumerate()
                    .for_each(|(idx, offset)| {
                        let fan_speed = MAX_FAN_SPEED / 100 * (self.fans[idx] as u16);
                        out[offset] = (self.fans[idx] as u16 * 255 / 100) as u8;
                        out[offset + 1] = (fan_speed & 255) as u8;
                        out[offset + 2] = (fan_speed >> 8) as u8;
                    });
                out
            }
            CMD_SET_COOLING => {
                for (idx, offset) in FAN_DUTY_OFFSETS.into_iter().enumerate() {
                    self.fans[idx] = (data[offset + 4] as u16 * 100 / 255) as u8;
                }
                let duty: u8 = (self.fans[0] + self.fans[1]) / 2;
                if duty > self.change_high {
                    self.temp -= 100 + ((duty - self.change_high) / 10) as u16;
                }
                if duty < self.change_low {
                    self.temp += 100;
                }
                vec![]
            }
            _ => {
                return Err(BuccaneerError::Protocol(format!(
                    "unknown command: {:?}",
                    data[3]
                )));
            }
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::hydro_platinum::*;

    #[test]
    fn test_get_temp() {
        let mut mock_device = MockHydroDevice::new(3050, 60, 40);
        mock_device.fans = [10, 20, 30];
        let mut hydro = HydroPlatinum::new(
            mock_device,
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
        )
        .unwrap();

        assert_eq!(hydro.get_temperature().unwrap(), 30.49);
        assert_eq!(hydro.get_fan_speed().unwrap(), vec![200, 400, 600]);
        assert_eq!(hydro.get_fan_duty().unwrap(), vec![9, 20, 29]);
    }

    #[test]
    fn test_set_temp() {
        let mut mock_device = MockHydroDevice::new(3050, 60, 40);
        mock_device.fans = [10, 20, 30];
        let mut hydro = HydroPlatinum::new(
            mock_device,
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
        )
        .unwrap();
        _ = hydro.set_fan_duty(50);
        _ = hydro.get_temperature();

        assert_eq!(hydro.get_fan_duty().unwrap(), vec![48, 48, 29]);
    }
}
