

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::thread;

use crate::cooler::{Cooler, CoolingDevice, DeviceSnapshot, FanDuty};
use crate::error::{BuccaneerError, BuccaneerResult};

pub const CORE_REPORT_LENGTH: usize = 96;
const FAN_COUNT: usize = 6;

const CMD_WAKE: [u8; 4] = [0x01, 0x03, 0x00, 0x02];
const CMD_SLEEP: [u8; 4] = [0x01, 0x03, 0x00, 0x01];
const CMD_GET_FIRMWARE: [u8; 2] = [0x02, 0x13];
const CMD_CLOSE_ENDPOINT: [u8; 3] = [0x05, 0x01, 0x00];
const CMD_OPEN_ENDPOINT: [u8; 2] = [0x0d, 0x00];
const CMD_READ_INITIAL: [u8; 3] = [0x08, 0x00, 0x01];
const CMD_READ_MORE: [u8; 3] = [0x08, 0x00, 0x02];
const CMD_READ_FINAL: [u8; 3] = [0x08, 0x00, 0x03];
const CMD_WRITE: [u8; 2] = [0x06, 0x00];
const CMD_WRITE_MORE: [u8; 2] = [0x07, 0x00];

const MODE_GET_SPEEDS: [u8; 1] = [0x17];
const MODE_GET_TEMPS: [u8; 1] = [0x21];
const MODE_CONNECTED_SPEEDS: [u8; 1] = [0x1a];
const MODE_HW_SPEED_MODE: [u8; 2] = [0x60, 0x6d];
const MODE_HW_FIXED_PERCENT: [u8; 2] = [0x61, 0x6d];
const MODE_LED_COUNT: [u8; 1] = [0x20];

const DATA_TYPE_SPEEDS: [u8; 2] = [0x06, 0x00];
const DATA_TYPE_TEMPS: [u8; 2] = [0x10, 0x00];
const DATA_TYPE_CONNECTED_SPEEDS: [u8; 2] = [0x09, 0x00];
const DATA_TYPE_HW_SPEED_MODE: [u8; 2] = [0x03, 0x00];
const DATA_TYPE_HW_FIXED_PERCENT: [u8; 2] = [0x04, 0x00];
const DATA_TYPE_LED_COUNT: [u8; 2] = [0x0f, 0x00];

const FAN_MODE_FIXED_PERCENT: u8 = 0x00;

#[derive(Clone)]
struct CachedReadings {
    speeds: Vec<u16>,
    temps: Vec<Option<f32>>,
    last_read: Instant,
}

/// Represents a Corsair Commander Core or Commander Core XT device.
pub struct CommanderCore<C: Cooler> {
    inner: Arc<Mutex<InnerCommanderCore<C>>>,
}

struct InnerCommanderCore<C: Cooler> {
    cooler: C,
    has_pump: bool,
    fw_version: String,
    connected_fans: Vec<bool>,
    connected_temps: Vec<bool>,
    temp_labels: HashMap<u8, String>,
    fan_labels: HashMap<u8, String>,
    cache: Option<CachedReadings>,
}

impl<C: Cooler + 'static> CommanderCore<C> {
    /// Sends a raw command to the Commander Core device and verifies the response.
    fn send_command(
        cooler: &mut C,
        command: &[u8],
        data: Option<&[u8]>,
    ) -> BuccaneerResult<Vec<u8>> {
        let mut buf = [0u8; CORE_REPORT_LENGTH + 1];
        buf[0] = 0x00; // Report ID
        buf[1] = 0x08; // Always 0x08 for outgoing Commander Core commands
        let cmd_start = 2;
        let data_start = cmd_start + command.len();
        buf[cmd_start..data_start].copy_from_slice(command);
        if let Some(d) = data {
            let data_end = (data_start + d.len()).min(CORE_REPORT_LENGTH + 1);
            buf[data_start..data_end].copy_from_slice(&d[..data_end - data_start]);
        }

        cooler.clear_enqueued_reports()?;
        cooler.write(&buf[..])?;

        let mut output = vec![0u8; CORE_REPORT_LENGTH];
        let start = Instant::now();
        let timeout = Duration::from_secs(2);
        loop {
            let n = cooler.read(&mut output[..])?;
            if n == 0 {
                if start.elapsed() >= timeout {
                    return Err(BuccaneerError::Protocol(format!(
                        "Timeout waiting for response from Commander Core for command {:02x}",
                        command[0]
                    )));
                }
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            if output[0] == 0x00 {
                if output[1] != command[0] {
                    log::warn!(
                        "Discarding mismatched packet: expected {:02x}, got {:02x}",
                        command[0],
                        output[1]
                    );
                    continue;
                }
                break;
            }
        }
        Ok(output)
    }


    /// Reads multi-packet endpoint data from the Commander Core.
    fn read_data(cooler: &mut C, mode: &[u8], data_type: &[u8]) -> BuccaneerResult<Vec<u8>> {
        Self::send_command(cooler, &CMD_OPEN_ENDPOINT, Some(mode))?;
        thread::sleep(Duration::from_millis(5));

        let result: BuccaneerResult<(Vec<u8>, Vec<u8>, Vec<u8>)> = (|| {
            let raw_data = Self::send_command(cooler, &CMD_READ_INITIAL, None)?;
            let more_raw_data = Self::send_command(cooler, &CMD_READ_MORE, None)?;
            let final_raw_data = Self::send_command(cooler, &CMD_READ_FINAL, None)?;
            Ok((raw_data, more_raw_data, final_raw_data))
        })();

        let close_res = Self::send_command(cooler, &CMD_CLOSE_ENDPOINT, None);

        let (raw_data, more_raw_data, final_raw_data) = result?;
        close_res?;

        if raw_data.len() < 5 || &raw_data[3..5] != data_type {
            return Err(BuccaneerError::Protocol(format!(
                "Device returned incorrect data type: expected {:?}, got {:?}",
                data_type,
                if raw_data.len() >= 5 {
                    &raw_data[3..5]
                } else {
                    &[]
                }
            )));
        }

        let mut result = Vec::with_capacity(277);
        result.extend_from_slice(&raw_data[5..]);
        if more_raw_data.len() > 3 {
            result.extend_from_slice(&more_raw_data[3..]);
        }
        if final_raw_data.len() > 3 {
            result.extend_from_slice(&final_raw_data[3..]);
        }
        Ok(result)
    }

    /// Writes multi-packet endpoint data to the Commander Core.
    fn write_data(
        cooler: &mut C,
        mode: &[u8],
        data_type: &[u8],
        data: &[u8],
    ) -> BuccaneerResult<()> {
        Self::read_data(cooler, mode, data_type)?;
        Self::send_command(cooler, &CMD_OPEN_ENDPOINT, Some(mode))?;
        thread::sleep(Duration::from_millis(5));

        let result: BuccaneerResult<()> = (|| {
            let data_len = data.len();
            let mut data_start_index = 0;
            while data_start_index < data_len {
                if data_start_index == 0 {
                    let packet_data_len = (CORE_REPORT_LENGTH - 9).min(data_len);
                    let mut buf = vec![0u8; 4 + data_type.len() + packet_data_len];
                    let total_len = (data_len + data_type.len()) as u16;
                    buf[0..2].copy_from_slice(&total_len.to_le_bytes());
                    buf[4..4 + data_type.len()].copy_from_slice(data_type);
                    buf[4 + data_type.len()..].copy_from_slice(&data[0..packet_data_len]);

                    Self::send_command(cooler, &CMD_WRITE, Some(&buf))?;
                    data_start_index += packet_data_len;
                } else {
                    let packet_data_len = (CORE_REPORT_LENGTH - 3).min(data_len - data_start_index);
                    let slice = &data[data_start_index..data_start_index + packet_data_len];
                    Self::send_command(cooler, &CMD_WRITE_MORE, Some(slice))?;
                    data_start_index += packet_data_len;
                }
            }
            Ok(())
        })();

        let close_res = Self::send_command(cooler, &CMD_CLOSE_ENDPOINT, None);
        result?;
        close_res?;
        Ok(())
    }

    /// Creates a new `CommanderCore` instance.
    pub fn new(
        cooler: C,
        name: &str,

        has_pump_opt: Option<bool>,
        temp_labels: HashMap<String, String>,
        fan_labels: HashMap<String, String>,
    ) -> BuccaneerResult<Self> {
        cooler.set_blocking_mode(false)?;

        let has_pump = match has_pump_opt {
            Some(val) => val,
            None => {
                let upper = name.to_uppercase();
                if upper.contains("XT") {
                    false
                } else {
                    upper.contains("AIO")
                        || upper.contains("CAPELLIX")
                        || upper.contains("ST")
                        || upper.contains("CORE")
                }
            }
        };

        let parsed_temp_labels = temp_labels
            .into_iter()
            .filter_map(|(k, v)| k.parse::<u8>().ok().map(|k_u8| (k_u8, v)))
            .collect::<HashMap<u8, String>>();

        let parsed_fan_labels = fan_labels
            .into_iter()
            .filter_map(|(k, v)| k.parse::<u8>().ok().map(|k_u8| (k_u8, v)))
            .collect::<HashMap<u8, String>>();

        let mut inner = InnerCommanderCore {
            cooler,
            has_pump,
            fw_version: String::new(),
            connected_fans: vec![],
            connected_temps: vec![],
            temp_labels: parsed_temp_labels,
            fan_labels: parsed_fan_labels,
            cache: None,
        };

        inner.with_wake(|in_ref| {
            // Safety reset: close endpoint in case it was left open by a previous crashed process
            let _ = CommanderCore::send_command(&mut in_ref.cooler, &CMD_CLOSE_ENDPOINT, None);

            let res = CommanderCore::send_command(&mut in_ref.cooler, &CMD_GET_FIRMWARE, None)?;
            if res.len() >= 6 {
                in_ref.fw_version = format!("{}.{}.{}", res[3], res[4], res[5]);
            } else {
                in_ref.fw_version = "0.0.0".to_string();
            }

            let _ = CommanderCore::read_data(
                &mut in_ref.cooler,
                &MODE_LED_COUNT,
                &DATA_TYPE_LED_COUNT,
            )?;

            let res = CommanderCore::read_data(
                &mut in_ref.cooler,
                &MODE_CONNECTED_SPEEDS,
                &DATA_TYPE_CONNECTED_SPEEDS,
            )?;
            let num_devices = if !res.is_empty() { res[0] as usize } else { 0 };
            for i in 0..num_devices {
                if i + 1 < res.len() {
                    in_ref.connected_fans.push(res[i + 1] == 0x07);
                } else {
                    in_ref.connected_fans.push(false);
                }
            }

            let res_temps =
                CommanderCore::read_data(&mut in_ref.cooler, &MODE_GET_TEMPS, &DATA_TYPE_TEMPS)?;
            let num_temps = if !res_temps.is_empty() {
                res_temps[0] as usize
            } else {
                0
            };
            for i in 0..num_temps {
                let offset = 1 + i * 3;
                if offset < res_temps.len() {
                    in_ref.connected_temps.push(res_temps[offset] == 0x00);
                } else {
                    in_ref.connected_temps.push(false);
                }
            }

            // Verify speed control register access (will return Protocol error if locked)
            let _ = CommanderCore::read_data(
                &mut in_ref.cooler,
                &MODE_HW_SPEED_MODE,
                &DATA_TYPE_HW_SPEED_MODE,
            )?;

            log::info!(
                "Commander Core XT initialized: Firmware={}, Connected Fans: {:?}, Connected Temps: {:?}",
                in_ref.fw_version,
                in_ref.connected_fans,
                in_ref.connected_temps
            );

            Ok(())
        })?;


        Ok(CommanderCore {
            inner: Arc::new(Mutex::new(inner)),
        })
    }

    /// Retrieves the current RPM of a specific fan.
    pub fn get_fan_speed(&self, fan: u8) -> BuccaneerResult<u16> {
        let mut inner = self.inner.lock().unwrap();
        let speeds = inner.get_cached_speeds()?;
        let idx = fan as usize;
        if idx >= speeds.len() {
            return Err(BuccaneerError::IndexOutOfBounds {
                name: "fan",
                index: idx,
                len: speeds.len(),
            });
        }
        Ok(speeds[idx])
    }

    /// Retrieves the current temperature from a specific sensor.
    pub fn get_temperature(&self, sensor: u8) -> BuccaneerResult<f32> {
        let mut inner = self.inner.lock().unwrap();
        let temps = inner.get_cached_temps()?;
        let idx = sensor as usize;
        if idx >= temps.len() {
            return Err(BuccaneerError::IndexOutOfBounds {
                name: "sensor",
                index: idx,
                len: temps.len(),
            });
        }
        temps[idx].ok_or_else(|| {
            BuccaneerError::Protocol(format!("Sensor {} disconnected or invalid", sensor))
        })
    }

    /// Sets the fan duty cycle (speed) for a slice of fans in a single transaction.
    pub fn set_fans_duty(&self, fans: &[u8], duty: u8) -> BuccaneerResult<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.with_wake(|in_ref| {
            // 1. Set hardware speed mode to fixed percent for specified fans
            let res = CommanderCore::read_data(
                &mut in_ref.cooler,
                &MODE_HW_SPEED_MODE,
                &DATA_TYPE_HW_SPEED_MODE,
            )?;
            if res.is_empty() {
                return Err(BuccaneerError::Protocol(
                    "Empty HW speed mode response".into(),
                ));
            }
            let device_count = res[0] as usize;
            let mut data = res[0..=(device_count.min(res.len() - 1))].to_vec();
            for &fan in fans {
                let chan = fan as usize;
                if chan + 1 < data.len() {
                    data[chan + 1] = FAN_MODE_FIXED_PERCENT;
                }
            }
            CommanderCore::write_data(
                &mut in_ref.cooler,
                &MODE_HW_SPEED_MODE,
                &DATA_TYPE_HW_SPEED_MODE,
                &data,
            )?;

            // 2. Set hardware fixed percent duty values for specified fans
            let res = CommanderCore::read_data(
                &mut in_ref.cooler,
                &MODE_HW_FIXED_PERCENT,
                &DATA_TYPE_HW_FIXED_PERCENT,
            )?;
            if res.is_empty() {
                return Err(BuccaneerError::Protocol(
                    "Empty HW fixed percent response".into(),
                ));
            }
            let device_count = res[0] as usize;
            let needed_len = device_count * 2 + 1;
            let mut data = res[0..(needed_len.min(res.len()))].to_vec();
            let duty_clamped = duty.min(100) as u16;
            let duty_le = duty_clamped.to_le_bytes();
            for &fan in fans {
                let chan = fan as usize;
                let i = chan * 2 + 1;
                if i + 2 <= data.len() {
                    data[i..i + 2].copy_from_slice(&duty_le);
                }
            }
            CommanderCore::write_data(
                &mut in_ref.cooler,
                &MODE_HW_FIXED_PERCENT,
                &DATA_TYPE_HW_FIXED_PERCENT,
                &data,
            )?;
            Ok(())
        })
    }
}

impl<C: Cooler> Clone for CommanderCore<C> {
    fn clone(&self) -> Self {
        CommanderCore {
            inner: self.inner.clone(),
        }
    }
}

impl<C: Cooler + 'static> InnerCommanderCore<C> {
    fn wake_device(&mut self) -> BuccaneerResult<()> {
        CommanderCore::send_command(&mut self.cooler, &CMD_WAKE, None)?;
        Ok(())
    }

    fn sleep_device(&mut self) -> BuccaneerResult<()> {
        CommanderCore::send_command(&mut self.cooler, &CMD_SLEEP, None)?;
        Ok(())
    }

    fn with_wake<R, F>(&mut self, f: F) -> BuccaneerResult<R>
    where
        F: FnOnce(&mut Self) -> BuccaneerResult<R>,
    {
        self.wake_device()?;
        thread::sleep(Duration::from_millis(10));
        let result = f(self);
        let _ = self.sleep_device();
        result
    }

    fn ensure_cache(&mut self) -> BuccaneerResult<()> {
        let needs_refresh = match &self.cache {
            Some(c) => c.last_read.elapsed() >= Duration::from_millis(500),
            None => true,
        };
        if needs_refresh {
            self.with_wake(|in_ref| {
                // 1. Speeds
                let res = CommanderCore::read_data(
                    &mut in_ref.cooler,
                    &MODE_GET_SPEEDS,
                    &DATA_TYPE_SPEEDS,
                )?;
                let num_speeds = if !res.is_empty() { res[0] as usize } else { 0 };
                let mut speeds = Vec::with_capacity(num_speeds);
                for i in 0..num_speeds {
                    let offset = 1 + i * 2;
                    if offset + 1 < res.len() {
                        speeds.push(u16::from_le_bytes([res[offset], res[offset + 1]]));
                    } else {
                        speeds.push(0);
                    }
                }

                // 2. Temps
                let res_temps = CommanderCore::read_data(
                    &mut in_ref.cooler,
                    &MODE_GET_TEMPS,
                    &DATA_TYPE_TEMPS,
                )?;
                let num_temps = if !res_temps.is_empty() {
                    res_temps[0] as usize
                } else {
                    0
                };
                let mut temps = Vec::with_capacity(num_temps);
                for i in 0..num_temps {
                    let offset = 1 + i * 3;
                    if offset + 2 < res_temps.len() {
                        let connected = res_temps[offset] == 0x00;
                        if connected {
                            let temp_raw =
                                u16::from_le_bytes([res_temps[offset + 1], res_temps[offset + 2]]);
                            temps.push(Some(temp_raw as f32 / 10.0));
                        } else {
                            temps.push(None);
                        }
                    } else {
                        temps.push(None);
                    }
                }

                in_ref.cache = Some(CachedReadings {
                    speeds,
                    temps,
                    last_read: Instant::now(),
                });
                Ok(())
            })?;
        }
        Ok(())
    }

    fn get_cached_temps(&mut self) -> BuccaneerResult<Vec<Option<f32>>> {
        self.ensure_cache()?;
        Ok(self.cache.as_ref().unwrap().temps.clone())
    }

    fn get_cached_speeds(&mut self) -> BuccaneerResult<Vec<u16>> {
        self.ensure_cache()?;
        Ok(self.cache.as_ref().unwrap().speeds.clone())
    }
}

impl<C: Cooler + 'static> CoolingDevice for CommanderCore<C> {
    fn read_snapshot(&mut self) -> BuccaneerResult<DeviceSnapshot> {
        let (active_sensors, active_fans, temp_labels, fan_labels, has_pump) = {
            let inner = self.inner.lock().unwrap();
            (
                inner.connected_temps.clone(),
                inner.connected_fans.clone(),
                inner.temp_labels.clone(),
                inner.fan_labels.clone(),
                inner.has_pump,
            )
        };

        let mut temperatures = HashMap::new();
        for (idx, &active) in active_sensors.iter().enumerate() {
            if active {
                let sensor_idx = idx as u8;
                if let Ok(temp) = self.get_temperature(sensor_idx)
                    && temp > 0.0
                {
                    let default_label = if has_pump && idx == 0 {
                        "Water Temp".to_string()
                    } else {
                        format!("Temp {}", if has_pump { idx } else { idx + 1 })
                    };
                    let label = temp_labels
                        .get(&sensor_idx)
                        .cloned()
                        .unwrap_or(default_label);
                    temperatures.insert(label, temp);
                }
            }
        }

        let mut fan_rpms = HashMap::new();
        for (idx, &active) in active_fans.iter().enumerate() {
            if active {
                let fan_idx = idx as u8;
                if let Ok(speed) = self.get_fan_speed(fan_idx) {
                    let default_label = if has_pump && idx == 0 {
                        "Pump Speed".to_string()
                    } else {
                        format!("Fan {}", if has_pump { idx } else { idx + 1 })
                    };
                    let label = fan_labels.get(&fan_idx).cloned().unwrap_or(default_label);
                    fan_rpms.insert(label, speed);
                }
            }
        }

        Ok(DeviceSnapshot {
            temperatures,
            fan_rpms,
        })
    }

    fn apply_duties(&mut self, duties: &HashMap<String, FanDuty>) -> BuccaneerResult<()> {
        let (active_fans, fan_labels, has_pump) = {
            let inner = self.inner.lock().unwrap();
            (
                inner.connected_fans.clone(),
                inner.fan_labels.clone(),
                inner.has_pump,
            )
        };

        // Group fan channels by their target duty value
        let mut duty_groups: HashMap<u8, Vec<u8>> = HashMap::new();

        for (idx, &active) in active_fans.iter().enumerate() {
            if active {
                let fan_idx = idx as u8;
                let default_label = if has_pump && idx == 0 {
                    "Pump Speed".to_string()
                } else {
                    format!("Fan {}", if has_pump { idx } else { idx + 1 })
                };
                let label = fan_labels.get(&fan_idx).cloned().unwrap_or(default_label);
                let duty_opt = duties
                    .get(&label)
                    .or_else(|| duties.get(&format!("{}", fan_idx)));
                if let Some(duty) = duty_opt {
                    duty_groups.entry(duty.value()).or_default().push(fan_idx);
                }
            }
        }

        // Apply consolidated duties per group
        for (duty_val, fans_to_set) in duty_groups {
            if !fans_to_set.is_empty() {
                self.set_fans_duty(&fans_to_set, duty_val)?;
            }
        }

        Ok(())
    }
}

/// A mock implementation of a Commander Core device for testing.
pub struct MockCommanderCoreDevice {
    response_queue: Vec<Vec<u8>>,
    temp: u16,      // in tenths of a degree, e.g. 350 = 35.0 °C
    fans: [u16; 6], // RPMs
    change_high: u8,
    change_low: u8,
    open_mode: Option<Vec<u8>>,
}

impl MockCommanderCoreDevice {
    pub fn new(temp: u16, change_high: u8, change_low: u8) -> Self {
        Self {
            response_queue: vec![],
            temp,
            fans: [0u16; 6],
            change_high,
            change_low,
            open_mode: None,
        }
    }
}

impl Cooler for MockCommanderCoreDevice {
    fn set_blocking_mode(&self, _: bool) -> BuccaneerResult<()> {
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> BuccaneerResult<usize> {
        if let Some(resp) = self.response_queue.first().cloned() {
            self.response_queue.remove(0);
            let len = resp.len().min(buf.len());
            buf[0..len].copy_from_slice(&resp[0..len]);
            Ok(len)
        } else {
            Ok(0)
        }
    }

    fn write(&mut self, data: &[u8]) -> BuccaneerResult<()> {
        if data.len() < 3 {
            return Ok(());
        }
        let cmd_byte = data[2];

        match cmd_byte {
            0x01 => {
                // Wake or Sleep
                if data.len() >= 6 && data[2..6] == CMD_WAKE {
                    self.response_queue.push(vec![0x00, 0x01, 0x03, 0x00, 0x02]);
                } else {
                    self.response_queue.push(vec![0x00, 0x01, 0x03, 0x00, 0x01]);
                }
            }
            0x02 => {
                // Get Firmware
                let mut resp = vec![0u8; CORE_REPORT_LENGTH];
                resp[0] = 0x00;
                resp[1] = 0x02;
                resp[3] = 1;
                resp[4] = 4;
                resp[5] = 2; // version 1.4.2
                self.response_queue.push(resp);
            }
            0x0d => {
                // Open Endpoint
                if data.len() >= 6 && data[4] == 0x60 && data[5] == 0x6d {
                    self.open_mode = Some(MODE_HW_SPEED_MODE.to_vec());
                } else if data.len() >= 6 && data[4] == 0x61 && data[5] == 0x6d {
                    self.open_mode = Some(MODE_HW_FIXED_PERCENT.to_vec());
                } else if data.len() >= 5 {
                    self.open_mode = Some(vec![data[4]]);
                }
                let mut resp = vec![0u8; CORE_REPORT_LENGTH];
                resp[0] = 0x00;
                resp[1] = 0x0d;
                self.response_queue.push(resp);
            }
            0x05 => {
                // Close Endpoint
                self.open_mode = None;
                let mut resp = vec![0u8; CORE_REPORT_LENGTH];
                resp[0] = 0x00;
                resp[1] = 0x05;
                self.response_queue.push(resp);
            }
            0x08 => {
                // Read Initial / More / Final
                let step = if data.len() >= 5 { data[4] } else { 0x01 };
                let mut resp = vec![0u8; CORE_REPORT_LENGTH];
                resp[0] = 0x00;
                resp[1] = 0x08;

                if step == 0x01
                    && let Some(ref mode) = self.open_mode
                {
                    if mode.as_slice() == MODE_CONNECTED_SPEEDS {
                        resp[3..5].copy_from_slice(&DATA_TYPE_CONNECTED_SPEEDS);
                        resp[5] = FAN_COUNT as u8;
                        for i in 0..FAN_COUNT {
                            resp[6 + i] = 0x07; // connected
                        }
                    } else if mode.as_slice() == MODE_GET_SPEEDS {
                        resp[3..5].copy_from_slice(&DATA_TYPE_SPEEDS);
                        resp[5] = FAN_COUNT as u8;
                        for i in 0..FAN_COUNT {
                            let rpm = self.fans[i];
                            let le = rpm.to_le_bytes();
                            resp[6 + i * 2..6 + i * 2 + 2].copy_from_slice(&le);
                        }
                    } else if mode.as_slice() == MODE_GET_TEMPS {
                        resp[3..5].copy_from_slice(&DATA_TYPE_TEMPS);
                        resp[5] = 4; // 4 sensors
                        for i in 0..4 {
                            let offset = 6 + i * 3;
                            resp[offset] = 0x00; // connected
                            let temp_le = self.temp.to_le_bytes();
                            resp[offset + 1..offset + 3].copy_from_slice(&temp_le);
                        }
                    } else if mode.as_slice() == MODE_HW_SPEED_MODE {
                        resp[3..5].copy_from_slice(&DATA_TYPE_HW_SPEED_MODE);
                        resp[5] = FAN_COUNT as u8;
                        for i in 0..FAN_COUNT {
                            resp[6 + i] = FAN_MODE_FIXED_PERCENT;
                        }
                    } else if mode.as_slice() == MODE_LED_COUNT {
                        resp[3..5].copy_from_slice(&DATA_TYPE_LED_COUNT);
                        resp[5] = FAN_COUNT as u8;
                        for i in 0..FAN_COUNT {
                            let offset = 6 + i * 4;
                            resp[offset..offset + 2].copy_from_slice(&2u16.to_le_bytes()); // connected
                            resp[offset + 2..offset + 4].copy_from_slice(&10u16.to_le_bytes()); // 10 leds
                        }
                    } else if mode.as_slice() == MODE_HW_FIXED_PERCENT {
                        resp[3..5].copy_from_slice(&DATA_TYPE_HW_FIXED_PERCENT);
                        resp[5] = FAN_COUNT as u8;
                        for i in 0..FAN_COUNT {
                            let offset = 6 + i * 2;
                            let duty_le = (self.fans[i] / 50).to_le_bytes();
                            resp[offset..offset + 2].copy_from_slice(&duty_le);
                        }
                    }
                }
                self.response_queue.push(resp);
            }
            0x06 | 0x07 => {
                // Write / Write More
                if let Some(ref mode) = self.open_mode
                    && mode.as_slice() == MODE_HW_FIXED_PERCENT
                    && data.len() >= 12
                {
                    // In packet 0x06, data starts at index 10 (after total len, 0x00s, and data type)
                    for i in 0..FAN_COUNT {
                        let offset = 11 + i * 2;
                        if offset + 1 < data.len() {
                            let duty = u16::from_le_bytes([data[offset], data[offset + 1]]);
                            self.fans[i] = duty * 50; // simulated 5000 max RPM at 100%
                            if duty as u8 > self.change_high {
                                self.temp = self.temp.saturating_sub(10);
                            } else if (duty as u8) < self.change_low {
                                self.temp = self.temp.saturating_add(10);
                            }
                        }
                    }
                }
                let mut resp = vec![0u8; CORE_REPORT_LENGTH];
                resp[0] = 0x00;
                resp[1] = cmd_byte;
                self.response_queue.push(resp);
            }
            _ => {
                let mut resp = vec![0u8; CORE_REPORT_LENGTH];
                resp[0] = 0x00;
                resp[1] = cmd_byte;
                self.response_queue.push(resp);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_commander_core_init_and_reads() {
        let mock_device = MockCommanderCoreDevice::new(350, 60, 40);
        let commander = CommanderCore::new(
            mock_device,
            "Commander CORE XT",
            None,
            HashMap::new(),
            HashMap::new(),
        )
        .expect("Failed to init CommanderCore");

        let inner = commander.inner.lock().unwrap();
        assert_eq!(inner.fw_version, "1.4.2");
        assert!(!inner.has_pump);
        assert_eq!(inner.connected_fans.len(), 6);
        assert_eq!(inner.connected_temps.len(), 4);
    }

    #[test]
    fn test_commander_core_snapshot_and_duties() {
        let mut mock_device = MockCommanderCoreDevice::new(380, 60, 40);
        mock_device.fans[0] = 2500; // 50%
        let mut commander = CommanderCore::new(
            mock_device,
            "iCUE Commander CORE",
            Some(true),
            HashMap::new(),
            HashMap::new(),
        )
        .expect("Failed to init CommanderCore");

        let snap = commander.read_snapshot().unwrap();
        assert_eq!(*snap.temperatures.get("Water Temp").unwrap(), 38.0);
        assert_eq!(*snap.fan_rpms.get("Pump Speed").unwrap(), 2500);

        let mut duties = HashMap::new();
        duties.insert("Pump Speed".to_string(), FanDuty::new(80).unwrap());
        assert!(commander.apply_duties(&duties).is_ok());
    }
}

