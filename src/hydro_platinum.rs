use log::{debug, warn};
use std::collections::HashMap;
use std::iter::Cycle;
use std::ops::RangeInclusive;
use std::{cell::RefCell, rc::Rc};

use crate::cooler::{Cooler, REPORT_LENGTH, Sensor};

const WRITE_PREFIX: u8 = 0x3f;
const CMD_GET_STATUS: u8 = 0xff;
const CMD_SET_COOLING: u8 = 0x14;

const FAN_STATUS_OFFSETS: [usize; 3] = [14, 21, 28]; // [("Fan 1", 14), ("Fan 2", 21), ("Pump", 28)]

const FAN_MODE_OFFSETS: [usize; 2] = [0x08, 0x0e];
const FAN_DUTY_OFFSETS: [usize; 2] = [0x08 + 5, 0x0e + 5];
// const FAN_PROFILE_OFFSETS: [usize; 2] = [0x1b, 0x29];

// const FEATURE_COOLING: u16 = 0b000;
// const FEATURE_COOLING2: u16 = 0b011;
//
// _FEATURE_LIGHTING = None
// _CMD_SET_LIGHTING1 = 0b100
// _CMD_SET_LIGHTING2 = 0b101
// _CMD_SET_LIGHTING3 = 0b110
//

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
    inner: Rc<RefCell<InnerHydroPlatinum<C>>>,
}

#[derive(Debug)]
struct InnerHydroPlatinum<C: Cooler> {
    cooler: C,
    sequence: Cycle<RangeInclusive<u8>>,
    temperature: u16,
    fan_duty: [u8; 3],
    fan_speed: [u16; 3],
    temp_labels: HashMap<String, String>,
    fan_labels: HashMap<String, String>,
}

/// Calculates the CRC8 checksum for a given slice of bytes using a specific polynomial.
///
/// # Arguments
/// * `data` - The slice of bytes for which to calculate the CRC.
///
/// # Returns
/// The calculated CRC8 checksum.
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
    ///
    /// Includes sequence number and CRC calculation.
    ///
    /// # Arguments
    /// * `command` - The command byte to send.
    /// * `data` - Optional additional data bytes to include in the command packet.
    ///
    /// # Returns
    /// A `Result` containing the response bytes, or an error string if the operation fails or CRC mismatches.
    fn send_command(&self, command: u8, data: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let mut buf = [0u8; REPORT_LENGTH + 1];
        buf[0] = 0x00; // Report ID (or 0)
        buf[1] = WRITE_PREFIX;
        buf[2] = self.inner.borrow_mut().sequence.next().unwrap() << 3;
        buf[3] = command;
        let start_at = 4;

        if let Some(data) = data {
            buf[start_at..start_at + data.len()].copy_from_slice(data);
        }

        buf[buf.len() - 1] = calculate_crc8(&buf[2..buf.len() - 1]);

        self.inner.borrow_mut().cooler.clear_enqueued_reports()?;
        self.inner.borrow_mut().cooler.write(&buf[..])?;

        let mut output = vec![0u8; REPORT_LENGTH];
        if 0 == self.inner.borrow_mut().cooler.read(&mut output[..])? {
            debug!("Short read!");
            return Ok(vec![]);
        }
        let crc = calculate_crc8(&output[1..output.len() - 1]);
        if crc != output[output.len() - 1] {
            warn!("CRC does not match: {crc} {}", output[output.len() - 1]);
        }
        Ok(output)
    }

    /// Creates a new `HydroPlatinum` instance.
    ///
    /// Initializes the internal state, including the sequence counter for commands.
    ///
    /// # Arguments
    /// * `cooler` - The underlying `Cooler` device to interact with.
    ///
    /// # Returns
    /// A `Result` containing the initialized `HydroPlatinum` instance, or an error string if initialization fails.
    pub fn new(
        cooler: C,
        temp_labels: HashMap<String, String>,
        fan_labels: HashMap<String, String>,
    ) -> Result<Self, String> {
        cooler.set_blocking_mode(false)?;

        Ok(HydroPlatinum {
            inner: Rc::new(RefCell::new(InnerHydroPlatinum {
                cooler,
                sequence: (1..=31).cycle(),
                temperature: 0,
                fan_duty: [0; 3],
                fan_speed: [0; 3],
                temp_labels,
                fan_labels,
            })),
        })
    }

    /// Creates a `HydroPlatinumSensor` instance, allowing temperature readings and fan control.
    ///
    /// # Returns
    /// A boxed `Sensor` trait object.
    pub fn get_sensor(&self) -> Box<dyn Sensor> {
        Box::new(HydroPlatinumSensor {
            hydro: HydroPlatinum {
                inner: self.inner.clone(),
            },
        })
    }

    /// Retrieves the current fan duty cycles for all fans on the Hydro Platinum.
    ///
    /// # Returns
    /// A `Result` containing a `Vec<u8>` of duty cycles (0-100%), or an error string if the reading fails.
    #[allow(dead_code)]
    pub fn get_fan_duty(&self) -> Result<Vec<u8>, String> {
        Ok(self.inner.borrow_mut().fan_duty.as_slice().to_vec())
    }

    /// Retrieves the current fan speeds (RPM) for all fans on the Hydro Platinum.
    ///
    /// # Returns
    /// A `Result` containing a `Vec<u16>` of fan speeds, or an error string if the reading fails.
    #[allow(dead_code)]
    pub fn get_fan_speed(&self) -> Result<Vec<u16>, String> {
        Ok(self.inner.borrow_mut().fan_speed.as_slice().to_vec())
    }

    /// Retrieves the current liquid temperature from the Hydro Platinum cooler.
    ///
    /// Also updates internal fan duty and speed states from the device's status report.
    ///
    /// # Returns
    /// A `Result` containing the temperature as an `f32`, or an error string if the reading fails.
    pub fn get_temperature(&self) -> Result<f32, String> {
        let out = self.send_command(CMD_GET_STATUS, None)?;
        self.inner.borrow_mut().temperature = out[8] as u16 * 100 + out[7] as u16 * 100 / 255;

        FAN_STATUS_OFFSETS
            .into_iter()
            .enumerate()
            .for_each(|(idx, offset)| {
                self.inner.borrow_mut().fan_duty[idx] = (out[offset] as u16 * 100 / 255) as u8;
                self.inner.borrow_mut().fan_speed[idx] =
                    u16::from_le_bytes([out[offset + 1], out[offset + 2]])
            });

        Ok(self.inner.borrow_mut().temperature as f32 / 100.0)
    }

    /// Sets the fan duty cycle (speed) for all controllable fans on the Hydro Platinum.
    ///
    /// # Arguments
    /// * `duty` - The desired fan duty cycle as a percentage (0-100).
    ///
    /// # Returns
    /// A `Result` indicating success or an error string if the operation fails.
    fn set_fan_duty(&self, duty: u8) -> Result<(), String> {
        // # cooling data starts at offset 3 and ends just before the PEC byte
        const SET_COOLING_DATA_LENGTH: usize = REPORT_LENGTH - 4;
        const SET_COOLING_DATA_PREFIX: [u8; 8] = [0x0, 0xff, 0x5, 0xff, 0xff, 0xff, 0xff, 0xff];

        const PUMP_MODE_OFFSET: usize = 0x14;
        const PROFILE_LENGTH_OFFSET: usize = 0x1a;
        const PROFILE_LENGTH: u8 = 7;
        // const CRITICAL_TEMPERATURE = 60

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

/// An implementation of the `Sensor` trait for a Hydro Platinum cooler.
pub struct HydroPlatinumSensor<C: Cooler> {
    hydro: HydroPlatinum<C>,
}

impl<C: Cooler + 'static> Sensor for HydroPlatinumSensor<C> {
    /// Retrieves the liquid temperature from the associated Hydro Platinum device.
    ///
    /// # Returns
    /// A `Result` containing the temperature as an `f32`, or an error string if the reading fails.
    fn get_temperature(&mut self) -> Result<f32, String> {
        self.hydro.get_temperature()
    }

    /// Sets the fan duty cycle for the Hydro Platinum's fans.
    ///
    /// # Arguments
    /// * `duty` - The desired fan duty cycle as a percentage (0-100).
    ///
    /// # Returns
    /// A `Result` indicating success or an error string if the operation fails.
    fn set_fan_duty(&mut self, duty: u8) -> Result<(), String> {
        self.hydro.set_fan_duty(duty)
    }

    /// Retrieves a formatted status string for the Hydro Platinum, including liquid temperature and fan/pump speeds.
    ///
    /// # Returns
    /// A `String` containing the status information.
    fn get_status(&mut self) -> String {
        let inner = self.hydro.inner.borrow();
        let temp_label = inner.temp_labels.get("temp").map(|s| s.as_str()).unwrap_or("Liquid");
        let fan1_label = inner.fan_labels.get("fan1").map(|s| s.as_str()).unwrap_or("Top Fan");
        let fan2_label = inner.fan_labels.get("fan2").map(|s| s.as_str()).unwrap_or("Bottom Fan");
        let pump_label = inner.fan_labels.get("pump").map(|s| s.as_str()).unwrap_or("Pump");

        format!(
            r#"{}: {:.02} °C
{}: {}
{}: {}
{}: {}"#,
            temp_label,
            inner.temperature as f32 / 100.0,
            fan1_label,
            inner.fan_speed[0],
            fan2_label,
            inner.fan_speed[1],
            pump_label,
            inner.fan_speed[2],
        )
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
    /// Creates a new `MockHydroDevice` instance.
    ///
    /// # Arguments
    /// * `temp` - Initial mock temperature in hundredths of a degree Celsius (e.g., 4000 for 40.00°C).
    /// * `change_high` - Duty cycle threshold above which temperature decreases.
    /// * `change_low` - Duty cycle threshold below which temperature increases.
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
    fn set_blocking_mode(&self, _: bool) -> Result<(), String> {
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        buf[0..self.response.len()].copy_from_slice(&self.response);
        let crc = calculate_crc8(&buf[1..buf.len() - 1]);
        buf[buf.len() - 1] = crc;
        let len = self.response.len();
        self.response.clear();
        Ok(len)
    }

    fn write(&mut self, data: &[u8]) -> Result<(), String> {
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
            _ => todo!(),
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
        let hydro = HydroPlatinum::new(mock_device, std::collections::HashMap::new(), std::collections::HashMap::new()).unwrap();

        assert_eq!(hydro.get_temperature().unwrap(), 30.49);
        assert_eq!(hydro.get_fan_speed().unwrap(), vec![200, 400, 600]);
        assert_eq!(hydro.get_fan_duty().unwrap(), vec![9, 20, 29]);
    }

    #[test]
    fn test_set_temp() {
        let mut mock_device = MockHydroDevice::new(3050, 60, 40);
        mock_device.fans = [10, 20, 30];
        let hydro = HydroPlatinum::new(mock_device, std::collections::HashMap::new(), std::collections::HashMap::new()).unwrap();
        _ = hydro.set_fan_duty(50);
        _ = hydro.get_temperature();

        assert_eq!(hydro.get_fan_duty().unwrap(), vec![48, 48, 29]);
    }
}
