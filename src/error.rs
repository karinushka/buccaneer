use thiserror::Error;

#[derive(Error, Debug)]
pub enum BuccaneerError {
    #[error("USB HID error: {0}")]
    Hid(#[from] hidapi::HidError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("IPC error: {0}")]
    Ipc(String),

    #[error("Device not found: {0}")]
    DeviceNotFound(String),

    #[error("Protocol checksum mismatch (expected {expected:02x}, got {actual:02x})")]
    CrcMismatch { expected: u8, actual: u8 },

    #[error("Invalid {name} index: {index} (available: {len})")]
    IndexOutOfBounds {
        name: &'static str,
        index: usize,
        len: usize,
    },

    #[error("Configuration error: {0}")]
    Config(String),

    #[error("Protocol error: {0}")]
    Protocol(String),
}

pub type BuccaneerResult<T> = Result<T, BuccaneerError>;
