use crate::error::{BuccaneerError, BuccaneerResult};
use hidapi::{HidApi, HidDevice};
use log::{debug, error, warn};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::thread;
use std::time::Duration;

pub const REPORT_LENGTH: usize = 64; // Standard report length for HID devices.
pub const REPORT_MAX_LENGTH: usize = 128; // Max report length across supported devices (e.g. Commander Core uses 96 bytes).

/// A domain value representing a commanded fan or pump speed percentage.
///
/// Invariant: Must strictly satisfy 0 <= value <= 100.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FanDuty(u8);

impl FanDuty {
    /// Creates a new FanDuty, enforcing the domain bound invariant (0..=100).
    pub fn new(percentage: u8) -> BuccaneerResult<Self> {
        if percentage > 100 {
            return Err(BuccaneerError::Config(format!(
                "FanDuty percentage {} exceeds 100% domain bound",
                percentage
            )));
        }
        Ok(Self(percentage))
    }

    /// Returns the raw percentage value (0..=100).
    pub fn value(&self) -> u8 {
        self.0
    }
}

/// An immutable bulk record of all thermal and rotational sensor state
/// captured from a `CoolingDevice` at a single point in time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DeviceSnapshot {
    /// Temperature readings in Celsius, keyed by sensor channel/label.
    pub temperatures: HashMap<String, f32>,
    /// Fan and pump rotational speeds in RPM, keyed by fan channel/label.
    pub fan_rpms: HashMap<String, u16>,
}

/// The domain port (seam) representing a physical or simulated fan controller.
/// Communicates exclusively via bulk immutable message passing.
pub trait CoolingDevice: Send {
    /// Captures an atomic, bulk snapshot of all device temperatures and fan speeds.
    fn read_snapshot(&mut self) -> BuccaneerResult<DeviceSnapshot>;

    /// Applies bulk fan duty commands across specified device channels in a single transaction.
    fn apply_duties(&mut self, duties: &HashMap<String, FanDuty>) -> BuccaneerResult<()>;
}

/// An in-memory, deterministic implementation of `CoolingDevice` used for fast unit testing
/// and dry-run simulation without physical hardware or byte-level protocol emulation.
#[derive(Debug, Clone)]
#[allow(unused)]
pub struct FakeCoolingDevice {
    pub snapshot: DeviceSnapshot,
    pub applied_duties: HashMap<String, FanDuty>,
}

#[allow(unused)]
impl FakeCoolingDevice {
    pub fn new(snapshot: DeviceSnapshot) -> Self {
        Self {
            snapshot,
            applied_duties: HashMap::new(),
        }
    }
}

impl CoolingDevice for FakeCoolingDevice {
    fn read_snapshot(&mut self) -> BuccaneerResult<DeviceSnapshot> {
        Ok(self.snapshot.clone())
    }

    fn apply_duties(&mut self, duties: &HashMap<String, FanDuty>) -> BuccaneerResult<()> {
        for (k, v) in duties {
            self.applied_duties.insert(k.clone(), *v);
            // Simulate fan RPM change (e.g. 5000 max RPM at 100%)
            self.snapshot
                .fan_rpms
                .insert(k.clone(), u16::from(v.value()) * 50);
        }
        Ok(())
    }
}

/// Internal byte-level HID transport seam for concrete `HardwareAdapter` implementations.
pub(crate) trait Cooler: Send {
    /// Sets the blocking mode for HID operations on the device.
    fn set_blocking_mode(&self, blocking: bool) -> BuccaneerResult<()>;

    /// Reads data from the cooling device into `buf`, returning the byte count read.
    fn read(&mut self, buf: &mut [u8]) -> BuccaneerResult<usize>;

    /// Writes `data` to the cooling device.
    fn write(&mut self, data: &[u8]) -> BuccaneerResult<()>;

    /// Clears enqueued HID reports by reading until the input buffer is empty.
    fn clear_enqueued_reports(&mut self) -> BuccaneerResult<()> {
        // Allow any in-flight USB packets to land in the OS buffer.
        thread::sleep(Duration::from_millis(15));
        let mut buf = [0u8; REPORT_MAX_LENGTH];
        while self.read(&mut buf[..])? != 0 {
            debug!("Flushing reports...");
        }
        Ok(())
    }
}

impl Cooler for HidDevice {
    fn set_blocking_mode(&self, blocking: bool) -> BuccaneerResult<()> {
        HidDevice::set_blocking_mode(self, blocking)?;
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> BuccaneerResult<usize> {
        Ok(HidDevice::read(self, buf)?)
    }

    fn write(&mut self, data: &[u8]) -> BuccaneerResult<()> {
        let written = HidDevice::write(self, data)?;
        if written < data.len() {
            error!("short write! {written}");
        }
        // Small delay for the device to process the outgoing HID report.
        thread::sleep(Duration::from_millis(50));
        Ok(())
    }
}

/// Opens a USB HID device by matching its product string and opening its specific device path.
pub(crate) fn open_device(name: &str) -> BuccaneerResult<HidDevice> {
    let api = HidApi::new()?;
    for device_info in api.device_list() {
        if device_info.product_string() == Some(name) {
            debug!(
                "Opening {:04x}:{:04x} - {} (Path: {:?})",
                device_info.vendor_id(),
                device_info.product_id(),
                name,
                device_info.path()
            );
            return Ok(api.open_path(device_info.path())?);
        }
    }
    Err(BuccaneerError::DeviceNotFound(name.to_string()))
}

/// Parses numeric channel label mappings (e.g. `"0" -> "Intake"`), warning on invalid keys.
pub(crate) fn parse_channel_labels(labels: HashMap<String, String>) -> HashMap<u8, String> {
    labels
        .into_iter()
        .filter_map(|(k, v)| match k.parse::<u8>() {
            Ok(idx) => Some((idx, v)),
            Err(_) => {
                warn!("Ignoring non-numeric channel label key '{}' -> '{}'", k, v);
                None
            }
        })
        .collect()
}

/// Splits a fully-qualified `"DeviceName/ChannelLabel"` address into its parts.
pub(crate) fn split_qualified_name(s: &str) -> Option<(&str, &str)> {
    s.split_once('/')
}
