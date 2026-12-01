//! The machine's identity: the GUID Windows gave it when it was installed.

use std::io;

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegGetValueW,
};
use windows_sys::w;

/// The UTF-16 units a GUID is read into, which is 36 and the NUL: more than
/// enough.
const UNITS: usize = 64;

/// `MachineGuid`, from the registry's 64-bit view.
pub fn guid() -> io::Result<String> {
    let mut guid = [0_u16; UNITS];
    let mut bytes = u32::try_from(size_of_val(&guid)).map_err(io::Error::other)?;
    // SAFETY: the key and value names are NUL-terminated constants, the
    // buffer holds `bytes` bytes, as the call is told, and both it and
    // `bytes` are locals that outlive the call. The value's type is not
    // asked for.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\Cryptography"),
            w!("MachineGuid"),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            std::ptr::null_mut(),
            guid.as_mut_ptr().cast(),
            &raw mut bytes,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(
            i32::try_from(status).map_err(io::Error::other)?,
        ));
    }
    // `bytes` is now the length written, the NUL the call ensures included.
    let units = usize::try_from(bytes).map_err(io::Error::other)? / size_of::<u16>();
    guid.get(..units)
        .and_then(|guid| guid.strip_suffix(&[0]))
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
        .and_then(|guid| String::from_utf16(guid).map_err(io::Error::other))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_machine_has_a_guid_and_it_is_the_same_each_time() {
        let found = guid().unwrap();
        assert_eq!(found.len(), 36, "{found}");
        assert_eq!(guid().unwrap(), found);
    }
}
