use crate::error::{BuccaneerError, BuccaneerResult};
use hidapi::{HidApi, HidDevice};
use log::{debug, error};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::thread;
use std::time::Duration;

pub const REPORT_LENGTH: usize = 64; // The standard report length for HID devices.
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
/// captured from a CoolingDevice at a single point in time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DeviceSnapshot {
    /// Temperature readings in Celsius, keyed by sensor channel/label.
    pub temperatures: HashMap<String, f32>,
    /// Fan and pump rotational speeds in RPM, keyed by fan channel/label.
    pub fan_rpms: HashMap<String, u16>,
}

impl DeviceSnapshot {
    pub fn format_status(&self) -> String {
        let mut lines = Vec::new();
        let mut temps: Vec<_> = self.temperatures.iter().collect();
        temps.sort_by_key(|(k, _)| (*k).clone());
        for (k, v) in temps {
            lines.push(format!("{}: {:.02} °C", k, v));
        }
        let mut fans: Vec<_> = self.fan_rpms.iter().collect();
        fans.sort_by_key(|(k, _)| (*k).clone());
        for (k, v) in fans {
            lines.push(format!("{}: {} RPM", k, v));
        }
        if lines.is_empty() {
            "-".to_string()
        } else {
            lines.join("\n")
        }
    }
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
                .insert(k.clone(), v.value() as u16 * 50);
        }
        Ok(())
    }
}

/// A trait defining the basic interface for interacting with a cooling device.
pub trait Cooler: Send {
    /// Sets the blocking mode for HID operations on the device.
    ///
    /// # Arguments
    /// * `blocking` - If `true`, read/write operations will block; otherwise, they will be non-blocking.
    ///
    /// # Returns
    /// A `Result` indicating success or an error string if the operation fails.
    fn set_blocking_mode(&self, blocking: bool) -> BuccaneerResult<()>;

    /// Reads data from the cooling device into the provided buffer.
    ///
    /// # Arguments
    /// * `buf` - A mutable slice to store the read data.
    ///
    /// # Returns
    /// A `Result` containing the number of bytes read, or an error string if the read operation fails.
    fn read(&mut self, buf: &mut [u8]) -> BuccaneerResult<usize>;

    /// Writes data from the provided slice to the cooling device.
    ///
    /// # Arguments
    /// * `data` - The slice of bytes to write to the device.
    ///
    /// # Returns
    /// A `Result` indicating success or an error string if the write operation fails.
    fn write(&mut self, data: &[u8]) -> BuccaneerResult<()>;

    /// Clears any enqueued reports from the device's buffer by repeatedly reading until no more data is available.
    ///
    /// # Returns
    /// A `Result` indicating success or an error string if a read operation fails.
    fn clear_enqueued_reports(&mut self) -> BuccaneerResult<()> {
        let mut buf = [0u8; REPORT_MAX_LENGTH];
        while 0 != self.read(&mut buf[..])? {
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
        let read_bytes = HidDevice::read(self, buf)?;
        Ok(read_bytes)
    }
    fn write(&mut self, data: &[u8]) -> BuccaneerResult<()> {
        let written = HidDevice::write(self, data)?;

        if written < data.len() {
            error!("short write! {written}");
        }

        // Wait for the write to propagate
        thread::sleep(Duration::from_millis(50)); // Small delay for async operations to complete if any
        Ok(())
    }
}

/// Opens an HID device by its product name.
///
/// # Arguments
/// * `name` - The product string name of the device to open (e.g., "H115i Platinum", "Commander PRO").
///
/// # Returns
/// A `Result` containing the opened `HidDevice` instance, or an error string if the device cannot be found or opened.
pub fn open_device(name: &str) -> BuccaneerResult<HidDevice> {
    let api = HidApi::new()?;
    for device_info in api.device_list() {
        if device_info.product_string().unwrap_or_default().eq(name) {
            debug!(
                "Opening {:04x}:{:04x} - {} (Path: {:?})",
                device_info.vendor_id(),
                device_info.product_id(),
                device_info.product_string().unwrap_or("N/A"),
                device_info.path()
            );
            let device = api.open(device_info.vendor_id(), device_info.product_id())?;
            return Ok(device);
        }
    }
    Err(BuccaneerError::DeviceNotFound(name.to_string()))
}

/// A mock implementation of the `Cooler` trait for testing purposes.
#[allow(dead_code)]
#[derive(Debug)]
pub struct MockCooler {
    answers: Vec<(Vec<u8>, Vec<u8>)>,
    response: Vec<u8>,
    pub request: Vec<u8>,
}

impl MockCooler {
    /// Creates a new `MockCooler` instance.
    #[allow(dead_code)]
    pub fn new() -> Self {
        MockCooler {
            answers: Vec::new(),
            response: Vec::new(),
            request: Vec::new(),
        }
    }

    /// Adds a predefined command-response pair to the mock cooler.
    ///
    /// When the mock cooler receives `command`, it will return `resp` on the next read.
    ///
    /// # Arguments
    /// * `command` - The expected command bytes.
    /// * `resp` - The response bytes to return for the given command.
    #[allow(dead_code)]
    pub fn add_response(&mut self, command: Vec<u8>, resp: Vec<u8>) {
        self.answers.push((command, resp));
    }
}

impl Cooler for MockCooler {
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
        self.request = Vec::from(data);
        if let Some((_, resp)) = self
            .answers
            .iter()
            .find(|(req, _)| req.eq(&data[0..req.len()]))
        {
            self.response = resp.clone();
            Ok(())
        } else {
            Err(BuccaneerError::Protocol(format!(
                "unknown command: {:?}",
                data[1]
            )))
        }
    }
}
