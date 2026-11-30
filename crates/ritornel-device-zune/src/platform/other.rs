use mtp_rs::ptp::PtpError;
use ritornel_device::DeviceError;

use crate::proto::map_ptp_error;

pub(crate) fn map_open_error(error: PtpError) -> DeviceError {
    map_ptp_error(error)
}
