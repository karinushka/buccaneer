use crate::cooler::{Cooler, CoolingDevice, DeviceSnapshot, FanDuty, parse_channel_labels};
use crate::error::{BuccaneerError, BuccaneerResult};
use log::{info, warn};
use std::collections::{HashMap, VecDeque};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const CORE_REPORT_LENGTH: usize = 96;
const FAN_COUNT: usize = 6;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);
const CACHE_TTL: Duration = Duration::from_millis(500);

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

struct CachedReadings {
    speeds: Vec<u16>,
    temps: Vec<Option<f32>>,
    last_read: Instant,
}

/// Represents a Corsair Commander Core, Commander Core XT, or ST device.
pub(crate) struct CommanderCore<C: Cooler> {
    cooler: C,
    has_pump: bool,
    fw_version: String,
    connected_fans: Vec<bool>,
    connected_temps: Vec<bool>,
    temp_labels: HashMap<u8, String>,
    fan_labels: HashMap<u8, String>,
    cache: Option<CachedReadings>,
}

impl<C: Cooler> CommanderCore<C> {
    /// Sends a raw command and waits up to `timeout` for a matching response report.
    fn send_command_with_timeout(
        cooler: &mut C,
        command: &[u8],
        data: Option<&[u8]>,
        timeout: Duration,
    ) -> BuccaneerResult<Vec<u8>> {
        let Some(&cmd_byte) = command.first() else {
            return Err(BuccaneerError::Protocol(
                "Commander Core command cannot be empty".to_string(),
            ));
        };

        let mut buf = [0u8; CORE_REPORT_LENGTH + 1];
        buf[0] = 0x00; // Report ID
        buf[1] = 0x08; // Outgoing Commander Core command marker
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
        loop {
            let n = cooler.read(&mut output[..])?;
            if n >= 2 && output[0] == 0x00 {
                if output[1] == cmd_byte {
                    return Ok(output);
                }
                warn!(
                    "Discarding mismatched packet: expected {:02x}, got {:02x}",
                    cmd_byte, output[1]
                );
            }

            if start.elapsed() >= timeout {
                return Err(BuccaneerError::Protocol(format!(
                    "Timeout waiting for response from Commander Core for command {:02x}",
                    cmd_byte
                )));
            }
            if n == 0 {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn send_command(
        cooler: &mut C,
        command: &[u8],
        data: Option<&[u8]>,
    ) -> BuccaneerResult<Vec<u8>> {
        Self::send_command_with_timeout(cooler, command, data, RESPONSE_TIMEOUT)
    }

    /// Reads multi-packet endpoint data and validates its data-type header.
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
            let actual = if raw_data.len() >= 5 {
                &raw_data[3..5]
            } else {
                &[]
            };
            return Err(BuccaneerError::Protocol(format!(
                "Device returned incorrect data type: expected {:?}, got {:?}",
                data_type, actual
            )));
        }

        let mut payload = Vec::with_capacity(277);
        payload.extend_from_slice(&raw_data[5..]);
        if more_raw_data.len() > 3 {
            payload.extend_from_slice(&more_raw_data[3..]);
        }
        if final_raw_data.len() > 3 {
            payload.extend_from_slice(&final_raw_data[3..]);
        }
        Ok(payload)
    }

    /// Writes multi-packet endpoint data after caller has already validated `data_type` via `read_data`.
    fn write_validated_data(
        cooler: &mut C,
        mode: &[u8],
        data_type: &[u8],
        data: &[u8],
    ) -> BuccaneerResult<()> {
        Self::send_command(cooler, &CMD_OPEN_ENDPOINT, Some(mode))?;
        thread::sleep(Duration::from_millis(5));

        let result: BuccaneerResult<()> = (|| {
            let data_len = data.len();
            let mut offset = 0;
            while offset < data_len {
                if offset == 0 {
                    let packet_data_len = (CORE_REPORT_LENGTH - 9).min(data_len);
                    let mut buf = vec![0u8; 4 + data_type.len() + packet_data_len];
                    let total_len = (data_len + data_type.len()) as u16;
                    buf[..2].copy_from_slice(&total_len.to_le_bytes());
                    buf[4..4 + data_type.len()].copy_from_slice(data_type);
                    buf[4 + data_type.len()..].copy_from_slice(&data[..packet_data_len]);

                    Self::send_command(cooler, &CMD_WRITE, Some(&buf))?;
                    offset += packet_data_len;
                } else {
                    let packet_data_len = (CORE_REPORT_LENGTH - 3).min(data_len - offset);
                    let slice = &data[offset..offset + packet_data_len];
                    Self::send_command(cooler, &CMD_WRITE_MORE, Some(slice))?;
                    offset += packet_data_len;
                }
            }
            Ok(())
        })();

        let close_res = Self::send_command(cooler, &CMD_CLOSE_ENDPOINT, None);
        result?;
        close_res?;
        Ok(())
    }

    /// Reads an endpoint (verifying `data_type`), transforms the payload, and writes it back once.
    fn modify_endpoint<F>(
        cooler: &mut C,
        mode: &[u8],
        data_type: &[u8],
        transform: F,
    ) -> BuccaneerResult<()>
    where
        F: FnOnce(&[u8]) -> BuccaneerResult<Vec<u8>>,
    {
        let current = Self::read_data(cooler, mode, data_type)?;
        let updated = transform(&current)?;
        Self::write_validated_data(cooler, mode, data_type, &updated)
    }

    fn with_wake<R, F>(&mut self, f: F) -> BuccaneerResult<R>
    where
        F: FnOnce(&mut Self) -> BuccaneerResult<R>,
    {
        Self::send_command(&mut self.cooler, &CMD_WAKE, None)?;
        thread::sleep(Duration::from_millis(10));
        let result = f(self);
        let _ = Self::send_command(&mut self.cooler, &CMD_SLEEP, None);
        result
    }

    /// Creates a new `CommanderCore` instance and probes firmware, sensors, and connected fans.
    pub(crate) fn new(
        cooler: C,
        name: &str,
        has_pump_opt: Option<bool>,
        temp_labels: HashMap<String, String>,
        fan_labels: HashMap<String, String>,
    ) -> BuccaneerResult<Self> {
        cooler.set_blocking_mode(false)?;

        let has_pump = has_pump_opt.unwrap_or_else(|| {
            let upper = name.to_uppercase();
            !upper.contains("XT")
                && (upper.contains("AIO")
                    || upper.contains("CAPELLIX")
                    || upper.contains("ST")
                    || upper.contains("CORE"))
        });

        let mut device = Self {
            cooler,
            has_pump,
            fw_version: String::new(),
            connected_fans: Vec::new(),
            connected_temps: Vec::new(),
            temp_labels: parse_channel_labels(temp_labels),
            fan_labels: parse_channel_labels(fan_labels),
            cache: None,
        };

        device.with_wake(|dev| {
            // Safety reset: close endpoint in case a previous process left it open.
            let _ = Self::send_command(&mut dev.cooler, &CMD_CLOSE_ENDPOINT, None);

            let res = Self::send_command(&mut dev.cooler, &CMD_GET_FIRMWARE, None)?;
            dev.fw_version = if res.len() >= 6 {
                format!("{}.{}.{}", res[3], res[4], res[5])
            } else {
                "0.0.0".to_string()
            };

            let _ = Self::read_data(&mut dev.cooler, &MODE_LED_COUNT, &DATA_TYPE_LED_COUNT)?;

            let res = Self::read_data(
                &mut dev.cooler,
                &MODE_CONNECTED_SPEEDS,
                &DATA_TYPE_CONNECTED_SPEEDS,
            )?;
            let num_devices = res.first().copied().map(usize::from).unwrap_or(0);
            dev.connected_fans = (0..num_devices)
                .map(|i| res.get(i + 1).copied() == Some(0x07))
                .collect();

            let res_temps = Self::read_data(&mut dev.cooler, &MODE_GET_TEMPS, &DATA_TYPE_TEMPS)?;
            let num_temps = res_temps.first().copied().map(usize::from).unwrap_or(0);
            dev.connected_temps = (0..num_temps)
                .map(|i| res_temps.get(1 + i * 3).copied() == Some(0x00))
                .collect();

            // Verify speed control register access (returns Protocol error if locked).
            let _ = Self::read_data(
                &mut dev.cooler,
                &MODE_HW_SPEED_MODE,
                &DATA_TYPE_HW_SPEED_MODE,
            )?;

            info!(
                "Commander Core '{}' initialized: Firmware={}, Connected Fans: {:?}, Connected Temps: {:?}",
                name, dev.fw_version, dev.connected_fans, dev.connected_temps
            );
            Ok(())
        })?;

        Ok(device)
    }

    fn ensure_cache(&mut self) -> BuccaneerResult<&CachedReadings> {
        let needs_refresh = self
            .cache
            .as_ref()
            .is_none_or(|c| c.last_read.elapsed() >= CACHE_TTL);
        if needs_refresh {
            self.with_wake(|dev| {
                let res = Self::read_data(&mut dev.cooler, &MODE_GET_SPEEDS, &DATA_TYPE_SPEEDS)?;
                let num_speeds = res.first().copied().map(usize::from).unwrap_or(0);
                let mut speeds = Vec::with_capacity(num_speeds);
                for i in 0..num_speeds {
                    let offset = 1 + i * 2;
                    let rpm = if offset + 1 < res.len() {
                        u16::from_le_bytes([res[offset], res[offset + 1]])
                    } else {
                        0
                    };
                    speeds.push(rpm);
                }

                let res_temps =
                    Self::read_data(&mut dev.cooler, &MODE_GET_TEMPS, &DATA_TYPE_TEMPS)?;
                let num_temps = res_temps.first().copied().map(usize::from).unwrap_or(0);
                let mut temps = Vec::with_capacity(num_temps);
                for i in 0..num_temps {
                    let offset = 1 + i * 3;
                    let reading = if offset + 2 < res_temps.len() && res_temps[offset] == 0x00 {
                        let raw =
                            u16::from_le_bytes([res_temps[offset + 1], res_temps[offset + 2]]);
                        Some(f32::from(raw) / 10.0)
                    } else {
                        None
                    };
                    temps.push(reading);
                }

                dev.cache = Some(CachedReadings {
                    speeds,
                    temps,
                    last_read: Instant::now(),
                });
                Ok(())
            })?;
        }
        Ok(self.cache.as_ref().expect("cache populated above"))
    }

    /// Sets independent fan duties for `(channel, duty)` pairs in a single wake/sleep transaction.
    pub(crate) fn set_channel_duties(&mut self, updates: &[(u8, u8)]) -> BuccaneerResult<()> {
        if updates.is_empty() {
            return Ok(());
        }
        self.with_wake(|dev| {
            // 1. Set hardware speed mode to fixed percent for all updated fans.
            Self::modify_endpoint(
                &mut dev.cooler,
                &MODE_HW_SPEED_MODE,
                &DATA_TYPE_HW_SPEED_MODE,
                |res| {
                    let Some(&count_byte) = res.first() else {
                        return Err(BuccaneerError::Protocol(
                            "Empty HW speed mode response".into(),
                        ));
                    };
                    let end = usize::from(count_byte).min(res.len() - 1);
                    let mut data = res[..=end].to_vec();
                    for &(fan, _) in updates {
                        let slot = usize::from(fan) + 1;
                        if slot < data.len() {
                            data[slot] = FAN_MODE_FIXED_PERCENT;
                        }
                    }
                    Ok(data)
                },
            )?;

            // 2. Write each fan's fixed-percent duty in one transaction.
            Self::modify_endpoint(
                &mut dev.cooler,
                &MODE_HW_FIXED_PERCENT,
                &DATA_TYPE_HW_FIXED_PERCENT,
                |res| {
                    let Some(&count_byte) = res.first() else {
                        return Err(BuccaneerError::Protocol(
                            "Empty HW fixed percent response".into(),
                        ));
                    };
                    let needed_len = usize::from(count_byte) * 2 + 1;
                    let mut data = res[..needed_len.min(res.len())].to_vec();
                    for &(fan, duty) in updates {
                        let i = usize::from(fan) * 2 + 1;
                        if i + 2 <= data.len() {
                            let duty_le = u16::from(duty.min(100)).to_le_bytes();
                            data[i..i + 2].copy_from_slice(&duty_le);
                        }
                    }
                    Ok(data)
                },
            )
        })
    }

    fn temp_label(&self, idx: usize) -> String {
        let sensor_idx = idx as u8;
        self.temp_labels
            .get(&sensor_idx)
            .cloned()
            .unwrap_or_else(|| {
                if self.has_pump && idx == 0 {
                    "Water Temp".to_string()
                } else {
                    format!("Temp {}", if self.has_pump { idx } else { idx + 1 })
                }
            })
    }

    fn fan_label(&self, idx: usize) -> String {
        let fan_idx = idx as u8;
        self.fan_labels.get(&fan_idx).cloned().unwrap_or_else(|| {
            if self.has_pump && idx == 0 {
                "Pump Speed".to_string()
            } else {
                format!("Fan {}", if self.has_pump { idx } else { idx + 1 })
            }
        })
    }
}

impl<C: Cooler> CoolingDevice for CommanderCore<C> {
    fn read_snapshot(&mut self) -> BuccaneerResult<DeviceSnapshot> {
        self.ensure_cache()?;
        let cache = self.cache.as_ref().expect("cache populated above");

        let mut temperatures = HashMap::new();
        for (idx, &active) in self.connected_temps.iter().enumerate() {
            if active
                && let Some(Some(temp)) = cache.temps.get(idx).copied()
                && temp > 0.0
            {
                temperatures.insert(self.temp_label(idx), temp);
            }
        }

        let mut fan_rpms = HashMap::new();
        for (idx, &active) in self.connected_fans.iter().enumerate() {
            if active && let Some(&speed) = cache.speeds.get(idx) {
                fan_rpms.insert(self.fan_label(idx), speed);
            }
        }

        Ok(DeviceSnapshot {
            temperatures,
            fan_rpms,
        })
    }

    fn apply_duties(&mut self, duties: &HashMap<String, FanDuty>) -> BuccaneerResult<()> {
        let updates: Vec<(u8, u8)> = self
            .connected_fans
            .iter()
            .enumerate()
            .filter(|(_, active)| **active)
            .filter_map(|(idx, _)| {
                let fan_idx = idx as u8;
                let label = self.fan_label(idx);
                let duty = duties
                    .get(&label)
                    .or_else(|| duties.get(&fan_idx.to_string()))?;
                Some((fan_idx, duty.value()))
            })
            .collect();

        self.set_channel_duties(&updates)
    }
}

/// A mock implementation of a Commander Core device for testing and simulation.
pub(crate) struct MockCommanderCoreDevice {
    response_queue: VecDeque<Vec<u8>>,
    temp: u16,      // in tenths of a degree, e.g. 350 = 35.0 °C
    fans: [u16; 6], // RPMs
    change_high: u8,
    change_low: u8,
    open_mode: Option<Vec<u8>>,
    #[cfg(test)]
    wake_count: usize,
}

impl MockCommanderCoreDevice {
    pub(crate) fn new(temp: u16, change_high: u8, change_low: u8) -> Self {
        Self {
            response_queue: VecDeque::new(),
            temp,
            fans: [0u16; 6],
            change_high,
            change_low,
            open_mode: None,
            #[cfg(test)]
            wake_count: 0,
        }
    }
}

impl Cooler for MockCommanderCoreDevice {
    fn set_blocking_mode(&self, _: bool) -> BuccaneerResult<()> {
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> BuccaneerResult<usize> {
        if let Some(resp) = self.response_queue.pop_front() {
            let len = resp.len().min(buf.len());
            buf[..len].copy_from_slice(&resp[..len]);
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
                if data.len() >= 6 && data[2..6] == CMD_WAKE {
                    #[cfg(test)]
                    {
                        self.wake_count += 1;
                    }
                    self.response_queue
                        .push_back(vec![0x00, 0x01, 0x03, 0x00, 0x02]);
                } else {
                    self.response_queue
                        .push_back(vec![0x00, 0x01, 0x03, 0x00, 0x01]);
                }
            }
            0x02 => {
                let mut resp = vec![0u8; CORE_REPORT_LENGTH];
                resp[0] = 0x00;
                resp[1] = 0x02;
                resp[3] = 1;
                resp[4] = 4;
                resp[5] = 2; // version 1.4.2
                self.response_queue.push_back(resp);
            }
            0x0d => {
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
                self.response_queue.push_back(resp);
            }
            0x05 => {
                self.open_mode = None;
                let mut resp = vec![0u8; CORE_REPORT_LENGTH];
                resp[0] = 0x00;
                resp[1] = 0x05;
                self.response_queue.push_back(resp);
            }
            0x08 => {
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
                        resp[6..6 + FAN_COUNT].fill(0x07); // connected
                    } else if mode.as_slice() == MODE_GET_SPEEDS {
                        resp[3..5].copy_from_slice(&DATA_TYPE_SPEEDS);
                        resp[5] = FAN_COUNT as u8;
                        for (i, &rpm) in self.fans.iter().enumerate() {
                            resp[6 + i * 2..8 + i * 2].copy_from_slice(&rpm.to_le_bytes());
                        }
                    } else if mode.as_slice() == MODE_GET_TEMPS {
                        resp[3..5].copy_from_slice(&DATA_TYPE_TEMPS);
                        resp[5] = 4; // 4 sensors
                        for i in 0..4 {
                            let offset = 6 + i * 3;
                            resp[offset] = 0x00; // connected
                            resp[offset + 1..offset + 3].copy_from_slice(&self.temp.to_le_bytes());
                        }
                    } else if mode.as_slice() == MODE_HW_SPEED_MODE {
                        resp[3..5].copy_from_slice(&DATA_TYPE_HW_SPEED_MODE);
                        resp[5] = FAN_COUNT as u8;
                        resp[6..6 + FAN_COUNT].fill(FAN_MODE_FIXED_PERCENT);
                    } else if mode.as_slice() == MODE_LED_COUNT {
                        resp[3..5].copy_from_slice(&DATA_TYPE_LED_COUNT);
                        resp[5] = FAN_COUNT as u8;
                        for i in 0..FAN_COUNT {
                            let offset = 6 + i * 4;
                            resp[offset..offset + 2].copy_from_slice(&2u16.to_le_bytes());
                            resp[offset + 2..offset + 4].copy_from_slice(&10u16.to_le_bytes());
                        }
                    } else if mode.as_slice() == MODE_HW_FIXED_PERCENT {
                        resp[3..5].copy_from_slice(&DATA_TYPE_HW_FIXED_PERCENT);
                        resp[5] = FAN_COUNT as u8;
                        for (i, &rpm) in self.fans.iter().enumerate() {
                            let offset = 6 + i * 2;
                            resp[offset..offset + 2].copy_from_slice(&(rpm / 50).to_le_bytes());
                        }
                    }
                }
                self.response_queue.push_back(resp);
            }
            0x06 | 0x07 => {
                if let Some(ref mode) = self.open_mode
                    && mode.as_slice() == MODE_HW_FIXED_PERCENT
                    && data.len() >= 12
                {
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
                self.response_queue.push_back(resp);
            }
            _ => {
                let mut resp = vec![0u8; CORE_REPORT_LENGTH];
                resp[0] = 0x00;
                resp[1] = cmd_byte;
                self.response_queue.push_back(resp);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MismatchedCooler;
    impl Cooler for MismatchedCooler {
        fn set_blocking_mode(&self, _: bool) -> BuccaneerResult<()> {
            Ok(())
        }
        fn read(&mut self, buf: &mut [u8]) -> BuccaneerResult<usize> {
            buf[0] = 0x00;
            buf[1] = 0xff; // Never matches CMD_GET_FIRMWARE (0x02)
            Ok(2)
        }
        fn write(&mut self, _: &[u8]) -> BuccaneerResult<()> {
            Ok(())
        }
        fn clear_enqueued_reports(&mut self) -> BuccaneerResult<()> {
            Ok(())
        }
    }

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

        assert_eq!(commander.fw_version, "1.4.2");
        assert!(!commander.has_pump);
        assert_eq!(commander.connected_fans.len(), 6);
        assert_eq!(commander.connected_temps.len(), 4);
    }

    #[test]
    fn test_commander_core_snapshot_and_single_wake_bulk_duties() {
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

        let wakes_before = commander.cooler.wake_count;
        let duties = HashMap::from([
            ("Pump Speed".to_string(), FanDuty::new(80).unwrap()),
            ("Fan 1".to_string(), FanDuty::new(40).unwrap()),
            ("Fan 2".to_string(), FanDuty::new(65).unwrap()),
        ]);
        commander.apply_duties(&duties).unwrap();

        // All distinct duties must be applied in a single wake/sleep cycle.
        assert_eq!(commander.cooler.wake_count, wakes_before + 1);
        assert_eq!(commander.cooler.fans[0], 4000);
        assert_eq!(commander.cooler.fans[1], 2000);
        assert_eq!(commander.cooler.fans[2], 3250);
    }

    #[test]
    fn test_send_command_times_out_on_mismatched_packets() {
        let mut cooler = MismatchedCooler;
        let res = CommanderCore::send_command_with_timeout(
            &mut cooler,
            &CMD_GET_FIRMWARE,
            None,
            Duration::from_millis(20),
        );
        assert!(res.is_err());
    }
}
