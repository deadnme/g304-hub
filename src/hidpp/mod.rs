pub mod onboard;
pub mod protocol;
pub mod transport;

use thiserror::Error;

/// Logitech USB Vendor ID.
pub const LOGITECH_VID: u16 = 0x046D;
/// G304 / G305 LIGHTSPEED Nano Receiver USB Product ID.
pub const G304_RECEIVER_PID: u16 = 0xC53F;
/// G304 / G305 Wireless Product ID (WPID).
#[allow(dead_code)]
pub const G304_WPID: u16 = 0x4074;

#[derive(Debug, Error)]
pub enum HidppError {
    #[error("HID API error: {0}")]
    Hid(#[from] hidapi::HidError),
    #[error("G304 LIGHTSPEED receiver (046D:C53F) not found")]
    ReceiverNotFound,
    #[error("G304 mouse is unreachable or asleep (timeout waiting for HID++ response)")]
    Timeout,
    #[error("HID++ 2.0 device error: code 0x{code:02X} ({name}) on feature 0x{feature_idx:02X} fn {fn_id}")]
    DeviceError {
        feature_idx: u8,
        fn_id: u8,
        code: u8,
        name: &'static str,
    },
    #[error("HID++ 1.0 receiver error: code 0x{0:02X}")]
    ReceiverError(u8),
    #[error("Feature 0x{0:04X} not supported by device")]
    UnsupportedFeature(u16),
    #[error("Invalid onboard memory data: {0}")]
    InvalidOnboardData(String),
    #[error("Invalid argument: {0}")]
    InvalidArgument(String),
}

impl HidppError {
    pub fn from_hidpp20_code(feature_idx: u8, fn_id: u8, code: u8) -> Self {
        let name = match code {
            0x01 => "Unknown",
            0x02 => "InvalidArgument",
            0x03 => "OutOfRange",
            0x04 => "HardwareError",
            0x05 => "LogitechInternal",
            0x06 => "InvalidFeatureIndex",
            0x07 => "InvalidFunctionId",
            0x08 => "Busy",
            0x09 => "Unsupported",
            _ => "Other",
        };
        Self::DeviceError {
            feature_idx,
            fn_id,
            code,
            name,
        }
    }

    pub fn is_disconnected(&self) -> bool {
        matches!(
            self,
            HidppError::ReceiverNotFound
                | HidppError::Timeout
                | HidppError::Hid(_)
                | HidppError::ReceiverError(0x08) // ResourceError / offline
        )
    }
}
