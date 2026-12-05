//! Linux: a Unix, whose background service is a systemd user unit, run by
//! the user's manager with the session bus and the sound server that MPRIS
//! and ALSA's default device reach, and whose media session is MPRIS on
//! that bus (`linux_mpris.rs`), served from the server's own runtime.

pub(crate) use super::unix::*;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use super::service::{installed, prepare};
use super::systemd::{UNIT, install, status, uninstall, unit};
use crate::{Env, Error};

pub(crate) use super::fallback::{run_service, wait};
#[cfg(feature = "media-session")]
pub(crate) use super::linux_mpris::Controls as MediaControls;

/// MPRIS is served from the server's runtime, so it leaves the session bus
/// while the runtime still runs.
#[cfg(feature = "media-session")]
pub(crate) const HAS_MEDIA_SESSION: bool = true;
#[cfg(feature = "media-session")]
pub(crate) const STOP_MEDIA_SESSION_WITH_SERVER: bool = true;

#[cfg(feature = "portable-sync")]
pub(crate) fn is_hidden_removable(_: &Path) -> bool {
    false
}

/// Every mounted volume that can be taken away.
#[cfg(feature = "portable-sync")]
pub(crate) fn volumes() -> Vec<ritornel_sync::device::Volume> {
    super::linux_volumes::Places::default().volumes()
}

/// What tells the disk a volume is on from every other.
#[cfg(feature = "portable-sync")]
pub(crate) fn disk_of(volume: &ritornel_sync::device::Volume) -> std::io::Result<String> {
    super::linux_volumes::Places::default()
        .on_disk(volume)
        .map(|(disk, ..)| disk)
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
}

/// Unmounts a volume and powers its disk off.
#[cfg(feature = "portable-sync")]
pub(crate) fn eject_volume(volume: &ritornel_sync::device::Volume) -> std::io::Result<()> {
    let places = super::linux_volumes::Places::default();
    super::linux_volumes::eject(&places, volume, &udisks)
}

/// Asks udisks, which a user may ask without being root.
#[cfg(feature = "portable-sync")]
fn udisks(verb: &str, device: &str) -> std::io::Result<()> {
    let output = Command::new("udisksctl")
        .args([verb, "--no-user-interaction", "-b", device])
        .stdin(std::process::Stdio::null())
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(if said.contains("busy") || said.contains("Busy") {
        std::io::Error::new(std::io::ErrorKind::ResourceBusy, said)
    } else {
        std::io::Error::other(said)
    })
}

/// Calls `wake` when something is mounted or unmounted: the kernel marks its
/// list of mounts then.
#[cfg(feature = "portable-sync")]
pub(crate) fn watch_volumes(wake: Box<dyn Fn() + Send + Sync>) -> Option<Box<dyn Send>> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    struct Stop(Arc<AtomicBool>);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let mounts = std::fs::File::open("/proc/self/mountinfo").ok()?;
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    std::thread::Builder::new()
        .name("ritornel-mounts".to_owned())
        .spawn(move || {
            // It looks up this often to see whether it is to end.
            let second = Timespec {
                tv_sec: 1,
                tv_nsec: 0,
            };
            while !stopped.load(Ordering::SeqCst) {
                let mut fds = [PollFd::new(&mounts, PollFlags::PRI | PollFlags::ERR)];
                match poll(&mut fds, Some(&second)) {
                    Ok(0) | Err(rustix::io::Errno::INTR) => {}
                    Ok(_) => wake(),
                    Err(_) => return,
                }
            }
        })
        .ok()?;
    Some(Box::new(Stop(stop)))
}

/// Where systemd looks for a user's own units.
fn units_dir(env: Env<'_>) -> Result<PathBuf, Error> {
    let config = env("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            env("HOME")
                .filter(|home| !home.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
        .ok_or_else(|| Error::Service("HOME is not set".to_owned()))?;
    Ok(config.join("systemd/user"))
}

/// The host name Avahi answers to by multicast DNS, which is the machine's
/// host name, when Avahi runs: without it, no other machine resolves the
/// name.
pub(crate) fn mdns_host() -> Option<String> {
    if !std::path::Path::new("/run/avahi-daemon/socket").exists() {
        return None;
    }
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    host.trim().split('.').next().map(str::to_owned)
}

/// The name an older build took from this computer, if it differs from
/// how the computer's name is read now: on this system, none.
pub(crate) fn legacy_computer_name() -> Option<String> {
    None
}

/// The machine's pretty name if one is set, as `hostnamectl` shows it, or
/// else its host name.
pub(crate) fn computer_name() -> Option<String> {
    let pretty = std::fs::read_to_string("/etc/machine-info")
        .ok()
        .and_then(|info| {
            info.lines().find_map(|line| {
                let value = line.strip_prefix("PRETTY_HOSTNAME=")?;
                Some(value.trim().trim_matches(['"', '\'']).to_owned())
            })
        })
        .filter(|name| !name.is_empty());
    pretty.or_else(|| std::fs::read_to_string("/proc/sys/kernel/hostname").ok())
}

/// The machine ID systemd sets when the system is installed, or D-Bus where
/// there is no systemd.
pub(crate) fn machine_id() -> Option<String> {
    super::linux_machine::id(&["/etc/machine-id", "/var/lib/dbus/machine-id"])
}

/// Holds an idle inhibitor lock through `systemd-inhibit`, which holds it
/// for as long as the `cat` it runs is reading: until this server closes
/// its end of the pipe, or ends. Screen blanking is not inhibited.
pub(crate) fn stay_awake(why: &str) -> std::io::Result<super::Awake> {
    Command::new("systemd-inhibit")
        .args([
            "--what=idle",
            "--mode=block",
            "--who=Ritornel",
            &format!("--why={why}"),
            "cat",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(super::Awake)
}

/// Writes the unit that serves `data_dir`, enables it and starts it,
/// replacing one registered before, and says what was done.
pub(crate) fn install_service(data_dir: Option<&Path>, env: Env<'_>) -> Result<String, Error> {
    let units = units_dir(env)?;
    let path = units.join(UNIT);
    // The log directory must be there before systemd opens the log in it.
    let (dir, program) = prepare(data_dir, env)?;
    install(&path, &unit(&program, dir.root()), &systemctl)?;
    Ok(installed(&program, &dir))
}

/// Stops the unit and removes it, and says what was done.
pub(crate) fn uninstall_service(env: Env<'_>) -> Result<String, Error> {
    let path = units_dir(env)?.join(UNIT);
    uninstall(&path, &systemctl).map(str::to_owned)
}

/// Says whether the unit is installed and running.
pub(crate) fn service_status(env: Env<'_>) -> Result<String, Error> {
    let path = units_dir(env)?.join(UNIT);
    let installed = std::fs::read_to_string(&path).ok();
    status(&path, installed.as_deref(), &systemctl)
}

fn systemctl(args: &[&OsStr]) -> Result<Output, Error> {
    Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .map_err(|error| Error::Service(format!("cannot run systemctl: {error}")))
}
