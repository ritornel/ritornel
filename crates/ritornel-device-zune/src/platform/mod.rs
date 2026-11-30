//! OS-specific error mapping for opening raw USB MTPZ devices.

use mtp_rs::ptp::PtpError;
use ritornel_device::DeviceError;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as system;

#[cfg(not(windows))]
mod other;
#[cfg(not(windows))]
use other as system;

/// Maps an error from opening a USB MTP device into a [`DeviceError`].
pub(crate) fn map_open_error(error: PtpError) -> DeviceError {
    system::map_open_error(error)
}
