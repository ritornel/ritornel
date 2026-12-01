use mtp_rs::ptp::PtpError;
use ritornel_device::DeviceError;

use crate::proto::{map_neutral_error, map_ptp_error};

/// On Windows, opening a Zune whose USB interface is bound to the inbox WPD
/// driver instead of WinUSB fails with `Unsupported`, `PermissionDenied`, or
/// `AccessDenied`; surface that distinctly as [`DeviceError::UnsupportedDriver`].
pub(crate) fn map_open_error(error: PtpError) -> DeviceError {
    if matches!(error, PtpError::Protocol { .. }) {
        return map_ptp_error(error);
    }
    match mtp_rs::Error::from(error) {
        mtp_rs::Error::Unsupported
        | mtp_rs::Error::PermissionDenied
        | mtp_rs::Error::AccessDenied => DeviceError::UnsupportedDriver,
        other => map_neutral_error(other),
    }
}
