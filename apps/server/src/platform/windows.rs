//! Windows: files inherit access from their parent directory, a lock on one
//! byte past the end of `server.lock`, in place of signals the console's
//! events and a hidden window to which the system's media transport controls
//! are tied (`windows_media.rs`), and a background service that is a task at
//! sign-in (`windows_service.rs`). What the standard library cannot ask is in
//! `ritornel-windows`.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use ritornel_contract::local;
use ritornel_windows::folder::{delete_verified_in, open_pinned_in, open_root, rename_verified_in};
use ritornel_windows::lock::{Hold, try_lock, unlock};
use tokio::runtime::Runtime;

use crate::Error;
use crate::error::io_error;
use crate::serve::Stop;

pub(crate) use super::fallback::{stay_awake, wait};
#[cfg(feature = "media-session")]
pub(crate) use super::windows_media::Controls as MediaControls;
pub(crate) use super::windows_service::{
    install_service, run_service, service_status, uninstall_service,
};

/// The media controls are tied to the hidden window, and Windows delivers
/// their buttons on a thread of its own: they need neither the main thread
/// nor the runtime. They are let go as the server stops, while the window
/// is still open.
#[cfg(feature = "media-session")]
pub(crate) const HAS_MEDIA_SESSION: bool = true;
#[cfg(feature = "media-session")]
pub(crate) const STOP_MEDIA_SESSION_WITH_SERVER: bool = true;

#[cfg(feature = "portable-sync")]
pub(crate) fn is_hidden_removable(_: &Path) -> bool {
    false
}

/// Every drive that can be taken away and holds a volume.
#[cfg(feature = "portable-sync")]
pub(crate) fn volumes() -> Vec<ritornel_sync::device::Volume> {
    use ritornel_windows::volume;
    volume::letters_of(volume::letters())
        .filter_map(|letter| {
            let drive = volume::describe(letter)?;
            let root = PathBuf::from(format!("{letter}:\\"));
            Some(ritornel_sync::device::Volume {
                identity: ritornel_sync::device::VolumeIdentity {
                    serial: drive.serial,
                    bytes: disk_space(&root).map(|(_, total)| total),
                    partition: drive.volume,
                },
                root,
                filesystem: drive.filesystem,
                removable: true,
                usb: drive
                    .usb
                    .map(|(vendor, product)| ritornel_sync::device::Usb {
                        vendor,
                        product,
                        ..ritornel_sync::device::Usb::default()
                    }),
            })
        })
        .collect()
}

/// The letter a volume is at.
#[cfg(feature = "portable-sync")]
fn letter_of(volume: &ritornel_sync::device::Volume) -> Option<char> {
    let root = plain_path(&volume.root);
    let mut name = root.to_str()?.chars();
    let letter = name.next().filter(char::is_ascii_alphabetic)?;
    (name.next() == Some(':')).then_some(letter)
}

/// What tells the disk a volume is on from every other.
#[cfg(feature = "portable-sync")]
pub(crate) fn disk_of(volume: &ritornel_sync::device::Volume) -> std::io::Result<String> {
    let letter =
        letter_of(volume).ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
    let (kind, number) = ritornel_windows::volume::disk(letter)?;
    Ok(format!("{kind}.{number}"))
}

/// Dismounts every volume of the disk a drive is on and ejects it.
#[cfg(feature = "portable-sync")]
pub(crate) fn eject_volume(volume: &ritornel_sync::device::Volume) -> std::io::Result<()> {
    let gone = || std::io::Error::from(std::io::ErrorKind::NotFound);
    let letter = letter_of(volume).ok_or_else(gone)?;
    // Another card may be in it now.
    let now = ritornel_windows::volume::describe(letter).ok_or_else(gone)?;
    if now.serial != volume.identity.serial {
        return Err(gone());
    }
    ritornel_windows::volume::eject(letter)
}

/// Calls `wake` when a drive's letter comes or goes. Windows tells only a
/// window of it, so the letters are looked at, which costs next to nothing.
#[cfg(feature = "portable-sync")]
pub(crate) fn watch_volumes(wake: Box<dyn Fn() + Send + Sync>) -> Option<Box<dyn Send>> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Stop(Arc<AtomicBool>);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    std::thread::Builder::new()
        .name("ritornel-drives".to_owned())
        .spawn(move || {
            let mut held = ritornel_windows::volume::letters();
            while !stopped.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_secs(1));
                let now = ritornel_windows::volume::letters();
                if now != held {
                    held = now;
                    wake();
                }
            }
        })
        .ok()?;
    Some(Box::new(Stop(stop)))
}

/// The host name Windows answers to by multicast DNS, which it does for its
/// own name since Windows 10.
pub(crate) fn mdns_host() -> Option<String> {
    host_name()
}

/// The computer's name, in the case it was set.
pub(crate) fn computer_name() -> Option<String> {
    host_name()
}

/// The GUID Windows gave the machine when it was installed.
pub(crate) fn machine_id() -> Option<String> {
    ritornel_windows::machine::guid().ok()
}

/// The machine's DNS host name, as it was set (`Studio-PC`), or else
/// `COMPUTERNAME`, the NetBIOS name, which Windows upper-cases and cuts to
/// 15 characters.
fn host_name() -> Option<String> {
    ritornel_windows::name::dns_host_name()
        .ok()
        .filter(|name| !name.is_empty())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
}

/// New directories inherit access from their parent.
pub(crate) fn create_private_dir(path: &Path) -> Result<(), Error> {
    std::fs::create_dir_all(path).map_err(io_error("create", path))
}

pub(crate) fn create_new_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir(path)
}

/// Nothing: a folder cannot be flushed on every file system a rename works
/// on, so [`rename_dir`] writes its rename through to the disk instead
/// (docs/internals/platforms.md, "Windows").
pub(crate) fn sync_dir(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// A path without the `\\?\` that `canonicalize` puts before it, where the
/// path means the same without it: within `MAX_PATH`, and with no name
/// ending in a dot or a space, which Windows would otherwise drop.
pub(crate) fn plain_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let (plain, rest) = if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        (format!(r"\\{share}"), share)
    } else if let Some(local) = text
        .strip_prefix(r"\\?\")
        .filter(|local| local.as_bytes().get(1) == Some(&b':'))
    {
        (local.to_owned(), local)
    } else {
        return path.to_owned();
    };
    let same = plain.len() < 260
        && rest
            .split('\\')
            .all(|name| !name.ends_with('.') && !name.ends_with(' '));
    if same {
        PathBuf::from(plain)
    } else {
        path.to_owned()
    }
}

/// Renames the whole file at `from` to `to`, only if nothing is at `to`,
/// and asks for the rename to be written through to the disk.
pub(crate) fn rename_new_file(from: &Path, to: &Path) -> std::io::Result<()> {
    ritornel_windows::file::rename_through(from, to)
}

/// Whether [`rename_new_file`] failed because the disk has no hard links:
/// never, since a rename needs none.
pub(crate) fn no_hard_links(_error: &std::io::Error) -> bool {
    false
}

/// Renames the folder at `from` to `to`, asking for the rename to be
/// written through to the disk before this returns. It fails if something
/// is at `to`.
pub(crate) fn rename_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    ritornel_windows::file::rename_through(from, to)
}

/// Whether two paths, links followed, name the same folder: the same volume
/// and 128-bit file ID, however each is spelled. A file system that gives no
/// ID names no folder that is the same as another.
pub(crate) fn same_folder(a: &Path, b: &Path) -> std::io::Result<bool> {
    let id = |path: &Path| ritornel_windows::file::identity(&open_root(path, false)?);
    Ok(matches!((id(a)?, id(b)?), (Some(a), Some(b)) if a == b))
}

/// Returns whether an opened `file` and link-resolved `other` share the same volume and file ID.
pub(crate) fn same_opened_file(file: &File, other: &Path) -> std::io::Result<bool> {
    let ida = ritornel_windows::file::id_of(file)?;
    match ritornel_windows::file::id(other) {
        Ok(idb) => Ok(ida == idb),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(crate) fn is_non_dir_or_link_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotADirectory
            | std::io::ErrorKind::NotFound
            | std::io::ErrorKind::InvalidData
    ) || matches!(err.raw_os_error(), Some(267 | 1920 | 1921 | 4390))
}

/// An opened subdirectory held by handle with non-zero list access and no delete sharing.
pub(crate) struct OpenedSubdir {
    handle: File,
    id: (u64, u128),
}

impl OpenedSubdir {
    pub(crate) fn identity(&self) -> (u64, u128) {
        self.id
    }

    pub(crate) fn open_regular(&self, name: &str) -> std::io::Result<File> {
        open_pinned_in(&self.handle, name.as_ref(), false)
    }

    pub(crate) fn list_regular_files(&self) -> std::io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in ritornel_windows::folder::list(&self.handle)? {
            if entry.is_link() || entry.is_folder() {
                return Err(super::invalid_data("non-regular entry"));
            }
            names.push(
                entry
                    .name
                    .into_string()
                    .map_err(|_| super::invalid_data("non-UTF-8"))?,
            );
        }
        names.sort();
        Ok(names)
    }

    pub(crate) fn remove_verified(
        self,
        parent: &Path,
        name: &str,
        expected_files: &[String],
    ) -> std::io::Result<()> {
        super::verify_and_order_removal(self.list_regular_files()?, expected_files)?;
        let expected_id = self.id;
        drop(self);
        let parent_dir = open_root(parent, true)?;
        let (stage, handle) = (0..8)
            .find_map(|attempt| {
                let stage = format!(".ritornel-prune-{:x}-{attempt}", expected_id.1);
                match rename_verified_in(&parent_dir, name.as_ref(), stage.as_ref(), expected_id) {
                    Ok(dir) => Some(Ok((stage, dir))),
                    Err(e) if attempt < 7 && e.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(e) => Some(Err(e)),
                }
            })
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::AlreadyExists))??;
        let staged = OpenedSubdir {
            handle,
            id: expected_id,
        };
        (|| -> std::io::Result<()> {
            for file in
                super::verify_and_order_removal(staged.list_regular_files()?, expected_files)?
            {
                delete_verified_in(&staged.handle, file.as_ref(), None, false)?;
            }
            drop(staged);
            delete_verified_in(&parent_dir, stage.as_ref(), Some(expected_id), true)
        })()
        .map_err(|e| std::io::Error::other(format!("{e}; {}/{stage}", parent.display())))
    }
}

fn subdir(handle: File) -> std::io::Result<OpenedSubdir> {
    let id = ritornel_windows::file::identity(&handle)?
        .ok_or_else(|| super::invalid_data("missing directory identity"))?;
    Ok(OpenedSubdir { handle, id })
}

#[cfg(any(test, feature = "discs"))]
pub(crate) fn open_root_subdir(path: &Path) -> std::io::Result<OpenedSubdir> {
    subdir(open_root(path, false)?)
}

pub(crate) fn open_subdir_no_follow(parent: &Path, name: &str) -> std::io::Result<OpenedSubdir> {
    let root = open_root(parent, false)?;
    subdir(open_pinned_in(&root, name.as_ref(), true)?)
}

pub(crate) fn read_regular_in_dir(dir: &Path, name: &str, max: usize) -> std::io::Result<Vec<u8>> {
    let root = open_root(dir, false)?;
    super::read_bounded(open_pinned_in(&root, name.as_ref(), false)?, max)
}

/// Files inherit access from their directory, including the default under
/// the user's LocalAppData. A custom directory keeps the access its owner chose.
pub(crate) fn close_to_others(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

pub(crate) fn create_owner_only(_options: &mut OpenOptions) {}

pub(crate) fn create_private_file(path: &Path) -> std::io::Result<File> {
    File::create_new(path)
}

pub(crate) fn check_secret_files(_root: &Path) -> Result<(), Error> {
    Ok(())
}

pub(crate) fn check_secret(_path: &Path, _file: &File) -> Result<(), Error> {
    Ok(())
}

/// What this user may still write, and the total capacity, on the disk that
/// holds `path`, in bytes.
pub(crate) fn disk_space(path: &Path) -> Option<(u64, u64)> {
    ritornel_windows::file::disk_space(path).ok()
}

/// Tries to take the lock as a server holds it, without waiting. Windows
/// enforces a lock on what it covers, so a server holds one byte past the
/// file's end, and the pid in it can still be read
/// ([`local::WINDOWS_LOCK_BYTE`]).
pub(crate) fn take_lock(file: &File) -> std::io::Result<bool> {
    try_lock(file, local::WINDOWS_LOCK_BYTE, 1, Hold::Exclusive)
}

/// Whether the lock can be had shared: nothing but clients looking has it.
/// It is let go at once.
pub(crate) fn lock_shareable(file: &File) -> std::io::Result<bool> {
    if !try_lock(file, local::WINDOWS_LOCK_BYTE, 1, Hold::Shared)? {
        return Ok(false);
    }
    unlock(file, local::WINDOWS_LOCK_BYTE, 1).map(|()| true)
}

/// What watches for a stop: the hidden window, which the run keeps until
/// it has stopped, and then tells so ([`Signals::stopped`]), as a session
/// that is ending waits for that before it ends the process. The media
/// controls are tied to it while it is open.
#[derive(Debug)]
pub(crate) struct Signals(ritornel_windows::window::Window);

impl Signals {
    /// Says that the server has stopped, so that a session that is ending
    /// may end the process.
    pub(crate) fn stopped(&self) {
        self.0.stopped();
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        // Nothing more is tied to the window, which closes after this.
        #[cfg(feature = "media-session")]
        super::windows_media::tie_to(0);
    }
}

/// Sends a stop on what Windows has in place of signals: Ctrl+C, Ctrl+Break
/// and the console closing, when the server runs in one, and for a server
/// with no console, as one the desktop app or the background service starts
/// is, a hidden window asked to close (`taskkill /PID <pid>`, without `/F`)
/// or told that the session is ending. The handlers and the window are in
/// place when this returns.
pub(crate) fn watch_signals(runtime: &Runtime, stop: &Sender<Stop>) -> std::io::Result<Signals> {
    use ritornel_windows::window::{Closing, Window};
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown};

    let _in_runtime = runtime.enter();
    macro_rules! on {
        ($listen:expr, $reason:expr) => {{
            let mut signals = $listen?;
            let stop = stop.clone();
            runtime.spawn(async move {
                if signals.recv().await.is_some() {
                    // The main thread has gone only if it is stopping already.
                    let _ = stop.send(Stop::Signal($reason));
                }
            });
        }};
    }
    on!(ctrl_c(), "Ctrl+C");
    on!(ctrl_break(), "Ctrl+Break");
    on!(ctrl_close(), "console closed");
    on!(ctrl_logoff(), "session ending");
    on!(ctrl_shutdown(), "session ending");
    let stop = stop.clone();
    let window = Window::open("Ritornel server", move |why| {
        let _ = stop.send(Stop::Signal(match why {
            Closing::Asked => "asked to close",
            Closing::SessionEnding => "session ending",
        }));
    })?;
    #[cfg(feature = "media-session")]
    super::windows_media::tie_to(window.handle());
    Ok(Signals(window))
}

/// Nothing to change on Windows, where files inherit their parent's ACL.
#[cfg(test)]
pub(crate) fn set_shared_mode(_path: &Path) {}

/// Checks that `path` exists; Windows relies on the parent directory's ACL.
#[cfg(test)]
pub(crate) fn assert_private_mode(path: &Path) {
    assert!(path.exists(), "{}", path.display());
}

#[cfg(all(test, feature = "portable-sync"))]
mod tests {
    use super::*;

    #[test]
    fn a_volume_is_at_its_letter_however_its_root_is_written() {
        let at = |root: &str| {
            letter_of(&ritornel_sync::device::Volume {
                root: PathBuf::from(root),
                identity: ritornel_sync::device::VolumeIdentity::default(),
                filesystem: None,
                removable: true,
                usb: None,
            })
        };
        assert_eq!(at(r"E:\"), Some('E'));
        assert_eq!(at(r"\\?\E:\Sync"), Some('E'));
        assert_eq!(at(r"\\server\share"), None);
        assert_eq!(at(""), None);
    }
}
