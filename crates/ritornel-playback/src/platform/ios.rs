//! An app-local identifier for the current iOS boot.

use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::Path;

use crate::Id;

/// iOS restricts the kernel boot UUID. Read the kernel boot timestamp in
/// process and use it only to recognize this boot inside the app sandbox.
#[cfg(target_os = "ios")]
pub(crate) fn read_boot() -> Option<Id> {
    use sysctl::{Ctl, CtlType, CtlValue, Sysctl};

    let ctl = Ctl::new_with_type("kern.boottime", CtlType::Struct, "S,timeval").ok()?;
    let CtlValue::Struct(bytes) = ctl.value().ok()? else {
        return None;
    };
    // Darwin timeval: time_t seconds and i32 microseconds. Omit trailing padding.
    let timestamp = bytes.get(..size_of::<isize>() + size_of::<i32>())?;
    boot_marker(&std::env::temp_dir().join("ritornel-boot"), timestamp).ok()
}

/// Only the random ID leaves the device. A clock correction or a purged
/// temporary file starts a fresh comparison period on the next launch.
fn boot_marker(path: &Path, timestamp: &[u8]) -> std::io::Result<Id> {
    let mut file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.lock()?;
    let mut id = [0; 16];
    let mut saved = vec![0; timestamp.len()];
    if file.read_exact(&mut saved).is_ok() && saved == timestamp && file.read_exact(&mut id).is_ok()
    {
        return Ok(Id::from_bytes(id));
    }
    getrandom::fill(&mut id).map_err(std::io::Error::other)?;
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(timestamp)?;
    file.write_all(&id)?;
    Ok(Id::from_bytes(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launches_share_a_random_id_until_the_boot_changes_or_the_marker_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("boot");
        let first = boot_marker(&path, b"boot one").unwrap();
        assert_eq!(boot_marker(&path, b"boot one").unwrap(), first);
        let second = boot_marker(&path, b"boot two").unwrap();
        assert_ne!(second, first);
        assert_eq!(boot_marker(&path, b"boot two").unwrap(), second);
        std::fs::write(&path, b"boot two").unwrap();
        assert_ne!(boot_marker(&path, b"boot two").unwrap(), second);
    }
}
