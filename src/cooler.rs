use hidapi::{HidApi, HidDevice};
use log::{debug, error};
use std::thread;
use std::time::Duration;

pub const REPORT_LENGTH: usize = 64;

pub trait Cooler {
    fn set_blocking_mode(&self, blocking: bool) -> Result<(), String>;
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String>;
    fn write(&mut self, data: &[u8]) -> Result<(), String>;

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

pub trait Sensor {
    fn get_temperature(&mut self) -> Result<f32, String>;
    fn set_fan_duty(&mut self, duty: u8) -> Result<(), String>;
    fn get_status(&mut self) -> String {
        "-".to_string()
    }
}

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
    Err(String::from("Unable to find device '{name}'"))
}

#[derive(Debug)]
pub struct MockCooler {
    answers: Vec<(Vec<u8>, Vec<u8>)>,
    response: Vec<u8>,
    pub request: Vec<u8>,
}

impl MockCooler {
    pub fn new() -> Self {
        MockCooler {
            answers: Vec::new(),
            response: Vec::new(),
            request: Vec::new(),
        }
    }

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
