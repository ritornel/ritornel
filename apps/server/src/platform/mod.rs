//! Everything that differs from one system to another, behind one set of
//! plain functions and values. The rest of the server never names a system:
//! there is no `cfg` of an operating system outside this module.
//!
//! Each system has a file of its own (`mac.rs`, `linux.rs`, `windows.rs`),
//! and each offers the same names:
//!
//! - files and folders only the OS user can open, a folder synced, a
//!   folder renamed (on Windows, asking for it to be written through to
//!   the disk), and the free space beside them;
//! - the lock on `server.lock`, which a client tries as the contract says
//!   (`ritornel_contract::local`);
//! - what asks a running server to stop, and the main thread's wait for
//!   it ([`wait`]), which is a Mac's run loop;
//! - the background service: launchd's agent (`launchd.rs`) on a Mac and a
//!   systemd user unit (`systemd.rs`) on Linux, both built for the tests on
//!   every Unix, with what they share in `service.rs`, and on Windows a
//!   task at sign-in and the supervisor it runs (`windows_service.rs`);
//! - the media session: Now Playing on a Mac (`mac_now_playing.rs`), MPRIS
//!   on Linux (`linux_mpris.rs`), and the system's media transport controls
//!   on Windows (`windows_media.rs`);
//! - the computer's own name, which a server takes by default, the
//!   machine's identity, which scrobbling is bound to ([`machine_id`]), and
//!   keeping the machine from sleeping while satellites are linked to it
//!   ([`Awake`]);
//! - the volumes that can be taken away, told when one comes or goes, and
//!   ejecting one (`mac_volumes.rs`, `linux_volumes.rs` and, on Windows,
//!   `ritornel-windows`).
//!
//! A Mac and Linux are Unix, and take what they share from `unix.rs`. What
//! a system has no code of its own for, it takes from `fallback`: no
//! service, no media session, and a plain wait. Any other Unix takes
//! `unix.rs` and the fallback whole.

#[cfg(unix)]
mod unix;

#[cfg(any(target_os = "macos", all(test, unix)))]
mod launchd;
#[cfg(any(target_os = "macos", target_os = "linux", windows, all(test, unix)))]
mod service;
#[cfg(any(target_os = "linux", all(test, unix)))]
mod systemd;

#[cfg(any(target_os = "linux", all(test, unix)))]
mod linux_machine;
#[cfg(all(feature = "portable-sync", any(target_os = "linux", all(test, unix))))]
mod linux_volumes;
#[cfg(all(target_os = "macos", feature = "portable-sync"))]
mod mac_volumes;
#[cfg(all(target_os = "macos", feature = "portable-sync"))]
mod plist;

#[cfg(target_os = "macos")]
mod mac;
#[cfg(all(target_os = "macos", feature = "media-session"))]
mod mac_now_playing;
#[cfg(target_os = "macos")]
use mac as system;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(all(target_os = "linux", feature = "media-session"))]
mod linux_mpris;
#[cfg(target_os = "linux")]
use linux as system;

#[cfg(windows)]
mod windows;
#[cfg(all(windows, feature = "media-session"))]
mod windows_media;
#[cfg(windows)]
mod windows_service;
#[cfg(windows)]
use windows as system;

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
use other_unix as system;

#[cfg(test)]
pub(crate) use system::open_root_subdir;
#[cfg(feature = "media-session")]
pub(crate) use system::{HAS_MEDIA_SESSION, MediaControls, STOP_MEDIA_SESSION_WITH_SERVER};
pub(crate) use system::{
    OpenedSubdir, check_secret, check_secret_files, close_to_others, create_new_private_dir,
    create_owner_only, create_private_dir, create_private_file, disk_space, install_service,
    is_non_dir_or_link_error, lock_shareable, no_hard_links, open_subdir_no_follow, plain_path,
    read_regular_in_dir, rename_dir, rename_new_file, run_service, same_opened_file,
    service_status, stay_awake, sync_dir, take_lock, uninstall_service, wait, watch_signals,
};
#[cfg(feature = "portable-sync")]
pub(crate) use system::{disk_of, eject_volume, is_hidden_removable, volumes, watch_volumes};

pub(crate) fn invalid_data(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg)
}

pub(crate) fn read_bounded(file: std::fs::File, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut out = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    file.take(limit).read_to_end(&mut out)?;
    if out.len() > max_bytes {
        return Err(invalid_data("too large"));
    }
    Ok(out)
}

impl OpenedSubdir {
    pub(crate) fn read_regular_file(&self, name: &str, max: usize) -> std::io::Result<Vec<u8>> {
        read_bounded(self.open_regular(name)?, max)
    }
}

pub(crate) fn verify_and_order_removal(
    mut files: Vec<String>,
    expected_files: &[String],
) -> std::io::Result<Vec<String>> {
    let mut want = expected_files.to_vec();
    want.sort();
    files.sort();
    if files != want {
        return Err(std::io::Error::other("directory contents changed"));
    }
    if let Some(pos) = files.iter().position(|f| f == "backup.json") {
        let tail = files.remove(pos);
        files.push(tail);
    }
    Ok(files)
}

/// The computer's name, as the person who set it up named it: what a server
/// is called by default. `None` when it cannot be read.
pub(crate) fn computer_name() -> Option<String> {
    let name = system::computer_name()?;
    let name: String = name.chars().filter(|c| !c.is_control()).take(100).collect();
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// What the system tells this machine apart from every other by, which no
/// rename of it and no update of the system changes. `None` when it cannot
/// be read.
pub(crate) fn machine_id() -> Option<String> {
    let id = system::machine_id()?.trim().to_owned();
    (!id.is_empty()).then_some(id)
}

/// The name an older build took from this computer, where it differs from
/// how the name is read now (`COMPUTERNAME` on Windows): a server still
/// carrying it takes the computer's name as it is read now.
pub(crate) fn legacy_computer_name() -> Option<String> {
    system::legacy_computer_name()
}

/// The name this machine answers to on the local network by multicast DNS
/// (Bonjour), such as `studio-mac.local`, when it answers to one: what an
/// invite offers first, so that a hub whose address changes is still
/// found.
pub(crate) fn mdns_name() -> Option<String> {
    local_name(&system::mdns_host()?)
}

/// `host` as a `.local` name, if it is a label multicast DNS answers to:
/// not `localhost`, which no responder announces.
fn local_name(host: &str) -> Option<String> {
    let host = host.trim().to_ascii_lowercase();
    let host = host.strip_suffix(".local").unwrap_or(&host);
    let valid = (1..=63).contains(&host.len())
        && host != "localhost"
        && !host.starts_with('-')
        && !host.ends_with('-')
        && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    valid.then(|| format!("{host}.local"))
}

/// The machine kept from sleeping when idle, its screen still free to, for
/// as long as this is held. It is a helper process the system already has,
/// asked to hold the system's own assertion; dropping this ends it, and so
/// does the server's ending, however it ends.
#[derive(Debug)]
pub(crate) struct Awake(std::process::Child);

impl Awake {
    /// Whether the helper still holds the assertion. One the system
    /// refused has ended.
    pub(crate) fn holds(&mut self) -> bool {
        matches!(self.0.try_wait(), Ok(None))
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        // Closing its input ends a helper that waits on it; the rest are
        // ended here. Either way it is waited for, so none is left behind.
        drop(self.0.stdin.take());
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[cfg(test)]
pub(crate) use system::{assert_private_mode, set_shared_mode};

/// Any other Unix: what every Unix shares, and nothing of its own.
#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
mod other_unix {
    #[cfg(feature = "media-session")]
    pub(crate) use super::fallback::{
        HAS_MEDIA_SESSION, MediaControls, STOP_MEDIA_SESSION_WITH_SERVER,
    };
    pub(crate) use super::fallback::{
        computer_name, install_service, legacy_computer_name, machine_id, mdns_host, run_service,
        service_status, stay_awake, uninstall_service, wait,
    };
    #[cfg(feature = "portable-sync")]
    pub(crate) use super::fallback::{
        disk_of, eject_volume, is_hidden_removable, volumes, watch_volumes,
    };
    pub(crate) use super::unix::*;
}

/// The plain behaviour, for what a system has no code of its own for.
#[allow(dead_code, reason = "each system takes only what it lacks")]
mod fallback {
    use std::path::Path;
    use std::sync::mpsc::Receiver;

    use crate::{Env, Error};

    /// Waits until `stopped` gives a reason to stop. Only a Mac needs the
    /// main thread for its media session; elsewhere it simply waits.
    pub(crate) fn wait<T: Send + 'static>(stopped: Receiver<T>) -> Option<T> {
        stopped.recv().ok()
    }

    /// There is no background service here.
    fn no_service() -> Error {
        Error::Service(
            "it is built for macOS, Linux and Windows only so far; elsewhere run \
             `ritornel-server serve` under the system's service manager"
                .to_owned(),
        )
    }

    /// Only Windows runs a supervisor of its own: elsewhere the service
    /// manager starts the server again.
    pub(crate) fn run_service(_: &Path, _: Env<'_>) -> Result<(), Error> {
        Err(Error::Service(
            "`service run` is what the background service runs on Windows".to_owned(),
        ))
    }

    pub(crate) fn install_service(_: Option<&Path>, _: Env<'_>) -> Result<String, Error> {
        Err(no_service())
    }

    pub(crate) fn uninstall_service(_: Env<'_>) -> Result<String, Error> {
        Err(no_service())
    }

    pub(crate) fn service_status(_: Env<'_>) -> Result<String, Error> {
        Err(no_service())
    }

    /// The computer's name is not read here yet.
    pub(crate) fn computer_name() -> Option<String> {
        None
    }

    /// The machine's identity is not read here yet.
    pub(crate) fn machine_id() -> Option<String> {
        None
    }

    /// No older build named a server otherwise here.
    pub(crate) fn legacy_computer_name() -> Option<String> {
        None
    }

    /// Whether this machine answers to a name by multicast DNS is not
    /// known here yet.
    pub(crate) fn mdns_host() -> Option<String> {
        None
    }

    /// Keeping the machine awake is not built here yet.
    pub(crate) fn stay_awake(_why: &str) -> std::io::Result<super::Awake> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "keeping the machine awake is built for macOS and Linux only so far",
        ))
    }

    #[cfg(feature = "portable-sync")]
    pub(crate) fn is_hidden_removable(_: &std::path::Path) -> bool {
        false
    }

    /// No volume is looked for here.
    #[cfg(feature = "portable-sync")]
    pub(crate) fn volumes() -> Vec<ritornel_sync::device::Volume> {
        Vec::new()
    }

    #[cfg(feature = "portable-sync")]
    pub(crate) fn disk_of(_: &ritornel_sync::device::Volume) -> std::io::Result<String> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    #[cfg(feature = "portable-sync")]
    pub(crate) fn eject_volume(_: &ritornel_sync::device::Volume) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "ejecting a volume is built for macOS, Linux and Windows only so far",
        ))
    }

    #[cfg(feature = "portable-sync")]
    pub(crate) fn watch_volumes(_: Box<dyn Fn() + Send + Sync>) -> Option<Box<dyn Send>> {
        None
    }

    /// There is no media session: no Now Playing and no media keys.
    #[cfg(feature = "media-session")]
    pub(crate) const HAS_MEDIA_SESSION: bool = false;
    #[cfg(feature = "media-session")]
    pub(crate) const STOP_MEDIA_SESSION_WITH_SERVER: bool = false;

    /// Controls that are never opened.
    #[cfg(feature = "media-session")]
    #[derive(Debug)]
    pub(crate) enum MediaControls {}

    #[cfg(feature = "media-session")]
    impl MediaControls {
        pub(crate) fn open(
            _: crate::media_session::Keys,
            _: &tokio::runtime::Handle,
        ) -> Option<Self> {
            None
        }

        pub(crate) fn set_track(
            &mut self,
            _: &ritornel_playback::PlayerState,
            _: Option<&std::path::Path>,
        ) {
            match *self {}
        }

        pub(crate) fn set_state(&mut self, _: &ritornel_playback::PlayerState) {
            match *self {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::testing::Scratch;

    #[test]
    fn a_local_name_is_one_label_multicast_dns_answers_to() {
        assert_eq!(
            local_name("Studio-Mac\n").as_deref(),
            Some("studio-mac.local")
        );
        assert_eq!(
            local_name("studio-mac.local").as_deref(),
            Some("studio-mac.local")
        );
        let long = "a".repeat(64);
        for not in [
            "",
            "localhost",
            "-studio",
            "studio-",
            "studio mac",
            "studio.lan",
            &long,
        ] {
            assert_eq!(local_name(not), None, "{not}");
        }
    }

    #[test]
    fn the_machines_identity_is_the_same_each_time_it_is_read() {
        // A container may have none.
        let id = machine_id();
        assert!(
            id.as_ref()
                .is_none_or(|id| !id.is_empty() && id.trim() == id)
        );
        assert_eq!(machine_id(), id);
    }

    #[test]
    fn a_directory_that_exists_has_room_and_one_that_does_not_has_no_answer() {
        let scratch = Scratch::new();
        let (available, total) = disk_space(scratch.path()).unwrap();
        assert!(available > 0);
        assert!(total >= available);
        assert_eq!(disk_space(&scratch.path().join("missing")), None);
    }

    #[test]
    fn off_the_main_thread_waiting_is_only_waiting() {
        let (send, receive) = mpsc::channel();
        send.send(7).unwrap();
        assert_eq!(wait(receive), Some(7));
    }
}
