//! Everything that differs from one system to another, behind one set of
//! plain functions. The rest of this crate never names a system: there is
//! no `cfg` of an operating system outside this module.
//!
//! Each system has a file of its own (`mac.rs`, `linux.rs`, `windows.rs`),
//! and each offers the same names. A Mac and Linux are Unix, and take what
//! they share from `unix.rs`; any other Unix takes it from `other_unix`.
//! The rest of `mod.rs` is pure: how each kernel writes the boot it is on,
//! read by every system's tests.

pub(crate) use ritornel_audio::platform::read_at;

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
use mac as system;

#[cfg(any(target_os = "ios", test))]
mod ios;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(any(target_os = "linux", target_os = "android"))]
use linux as system;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as system;

#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "linux", target_os = "android"))
))]
use other_unix as system;

pub(crate) use system::{mono_ms, read_boot};

#[cfg(unix)]
mod unix;

/// The operating system of this host.
#[must_use]
pub fn current_platform() -> ritornel_contract::Platform {
    use ritornel_contract::Platform;
    if cfg!(target_os = "ios") {
        Platform::Ios
    } else if cfg!(target_os = "android") {
        Platform::Android
    } else if cfg!(target_os = "macos") {
        Platform::Mac
    } else if cfg!(target_os = "windows") {
        Platform::Windows
    } else if cfg!(target_os = "linux") {
        Platform::Linux
    } else {
        Platform::Other
    }
}

/// Other Unix systems share the monotonic clock. iOS also identifies its boot.
#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "linux", target_os = "android"))
))]
mod other_unix {
    #[cfg(target_os = "ios")]
    pub(crate) use super::ios::read_boot;

    pub(crate) fn mono_ms() -> i64 {
        super::unix::clock_ms(rustix::time::ClockId::Monotonic)
    }

    #[cfg(not(target_os = "ios"))]
    pub(crate) fn read_boot() -> Option<crate::Id> {
        None
    }
}

/// A boot ID as the kernel writes it: a UUID, in either case.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos", test))]
fn boot_id(text: &str) -> Option<crate::Id> {
    text.trim().to_ascii_lowercase().parse().ok()
}

/// The boot ID made from a Windows machine's GUID and its count of boots.
#[cfg(any(windows, test))]
fn windows_boot_id(machine: &str, boot: &str) -> crate::Id {
    let mut hasher = blake3::Hasher::new();
    for part in ["ritornel windows boot", machine.trim(), boot.trim()] {
        hasher.update(part.as_bytes());
        hasher.update(&[0]);
    }
    let hash = hasher.finalize();
    crate::Id::from_bytes(hash.as_bytes().first_chunk().copied().unwrap_or_default())
}

/// The value on the line of `reg query`'s output that names `name`:
/// `    BootId    REG_DWORD    0x4d`.
#[cfg(any(windows, test))]
fn reg_line(text: &str, name: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some(name)).then(|| words.last().map(str::to_owned))?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(any(target_os = "ios", target_os = "linux", target_os = "macos", windows))]
    fn the_platform_names_the_boot() {
        let boot = read_boot().expect("the kernel identifies this boot");
        assert_eq!(read_boot(), Some(boot));
    }

    #[test]
    fn a_boot_id_is_read_in_either_case_and_nothing_else_is_one() {
        let lower = boot_id("3b82e997-81c4-49bd-92d2-e45d57c83696\n").unwrap();
        assert_eq!(boot_id("3B82E997-81C4-49BD-92D2-E45D57C83696"), Some(lower));
        assert_eq!(boot_id(""), None);
        assert_eq!(boot_id("not a boot"), None);
    }

    #[test]
    fn a_windows_boot_is_its_machine_and_its_count_and_reg_is_read_by_name() {
        let text = "\r\nHKEY_LOCAL_MACHINE\\SYSTEM\r\n    BootId    REG_DWORD    0x4d\r\n\r\n";
        assert_eq!(reg_line(text, "BootId").as_deref(), Some("0x4d"));
        assert_eq!(reg_line(text, "Boot"), None);
        let machine = "6f3c0d0e-0000-4000-8000-000000000001";
        let this = windows_boot_id(machine, "0x4d");
        assert_eq!(windows_boot_id(machine, "0x4d\r\n"), this);
        assert_ne!(windows_boot_id(machine, "0x4e"), this);
        assert_ne!(
            windows_boot_id("6f3c0d0e-0000-4000-8000-000000000002", "0x4d"),
            this
        );
    }
}
