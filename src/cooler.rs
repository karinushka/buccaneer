use hidapi::{HidApi, HidDevice};
use log::{debug, error};
use std::thread;
use std::time::Duration;

pub const REPORT_LENGTH: usize = 64; // The standard report length for HID devices.

/// A trait defining the basic interface for interacting with a cooling device.
pub trait Cooler {
    /// Sets the blocking mode for HID operations on the device.
    ///
    /// # Arguments
    /// * `blocking` - If `true`, read/write operations will block; otherwise, they will be non-blocking.
    ///
    /// # Returns
    /// A `Result` indicating success or an error string if the operation fails.
    fn set_blocking_mode(&self, blocking: bool) -> Result<(), String>;

    /// Reads data from the cooling device into the provided buffer.
    ///
    /// # Arguments
    /// * `buf` - A mutable slice to store the read data.
    ///
    /// # Returns
    /// A `Result` containing the number of bytes read, or an error string if the read operation fails.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String>;

    /// Writes data from the provided slice to the cooling device.
    ///
    /// # Arguments
    /// * `data` - The slice of bytes to write to the device.
    ///
    /// # Returns
    /// A `Result` indicating success or an error string if the write operation fails.
    fn write(&mut self, data: &[u8]) -> Result<(), String>;

    /// Clears any enqueued reports from the device's buffer by repeatedly reading until no more data is available.
    ///
    /// # Returns
    /// A `Result` indicating success or an error string if a read operation fails.
    fn clear_enqueued_reports(&mut self) -> Result<(), String> {
        let mut buf = [0u8; REPORT_LENGTH + 1];
        while 0 != self.read(&mut buf[..])? {
            debug!("Flushing reports...");
        }
        Ok(())
    }
}

impl Cooler for HidDevice {
    fn set_blocking_mode(&self, blocking: bool) -> Result<(), String> {
        HidDevice::set_blocking_mode(self, blocking).map_err(|err| format!("Blocking mode: {err}"))
    }
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        HidDevice::read(self, buf).map_err(|err| format!("Error reading: {err}"))
    }
    fn write(&mut self, data: &[u8]) -> Result<(), String> {
        let written =
            HidDevice::write(self, data).map_err(|err| format!("Error writing: {err}"))?;

        if written < data.len() {
            error!("short write! {written}");
        }

        // Wait for the write to propagate
        thread::sleep(Duration::from_millis(50)); // Small delay for async operations to complete if any
        Ok(())
    }
}

/// A trait defining the interface for a sensor capable of providing temperature readings and controlling fan duty.
pub trait Sensor {
    /// Retrieves the current temperature reading from the sensor.
    ///
    /// # Returns
    /// A `Result` containing the temperature as an `f32`, or an error string if the reading fails.
    fn get_temperature(&mut self) -> Result<f32, String>;

    /// Sets the fan duty cycle (speed) for the associated fans.
    ///
    /// # Arguments
    /// * `duty` - The desired fan duty cycle as a percentage (0-100).
    ///
    /// # Returns
    /// A `Result` indicating success or an error string if the operation fails.
    fn set_fan_duty(&mut self, duty: u8) -> Result<(), String>;

    /// Retrieves a formatted status string for the sensor and its associated components (e.g., temperatures, fan speeds).
    ///
    /// # Returns
    /// A `String` containing the status information.
    fn get_status(&mut self) -> String {
        "-".to_string()
    }
}

/// Opens an HID device by its product name.
///
/// # Arguments
/// * `name` - The product string name of the device to open (e.g., "H115i Platinum", "Commander PRO").
///
/// # Returns
/// A `Result` containing the opened `HidDevice` instance, or an error string if the device cannot be found or opened.
pub fn open_device(name: &str) -> Result<HidDevice, String> {
    let api = HidApi::new().unwrap();
    for device_info in api.device_list() {
        if device_info.product_string().unwrap_or_default().eq(name) {
            debug!(
                "Opening {:04x}:{:04x} - {} (Path: {:?})",
                device_info.vendor_id(),
                device_info.product_id(),
                device_info.product_string().unwrap_or("N/A"),
                device_info.path()
            );
            return api
                .open(device_info.vendor_id(), device_info.product_id())
                .map_err(|err| format!("Error opening device '{name}': {err}"));
        }
    }
    Err(format!("Unable to find device '{name}'"))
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
        self.request = Vec::from(data);
        if let Some((_, resp)) = self
            .answers
            .iter()
            .find(|(req, _)| req.eq(&data[0..req.len()]))
        {
            self.response = resp.clone();
            Ok(())
        } else {
            Err(format!("unknown command: {:?}", data[1]))
        }
    }
}
