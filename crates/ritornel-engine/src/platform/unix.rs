//! Unix clocks and process priority.

#[cfg(test)]
use std::fs::Metadata;
#[cfg(test)]
use std::path::Path;
use std::process::{Child, Command};

use rustix::process::{Pid, getpriority_process, setpriority_process};
use rustix::time::ClockId;

/// Milliseconds on the clock `clock`.
pub(super) fn clock_ms(clock: ClockId) -> i64 {
    let now = rustix::time::clock_gettime(clock);
    now.tv_sec
        .saturating_mul(1000)
        .saturating_add(now.tv_nsec / 1_000_000)
}

/// How nice a program in the background is, at least.
const BACKGROUND_NICE: i32 = 10;

/// Starts `command` with no console window of its own. Unix has none to hide.
pub(crate) fn spawn_hidden(command: &mut Command) -> std::io::Result<Child> {
    command.spawn()
}

/// Starts `command` at a lower priority than the programs a person is
/// using. One whose priority cannot be lowered, or that has ended already,
/// runs as it is.
///
/// Linux lowers the program's first thread alone, and a thread that starts
/// after takes on its priority. That is all of an encoder: each works in one
/// thread, and waits for its standard input first.
pub(crate) fn spawn_in_background(command: &mut Command) -> std::io::Result<Child> {
    let child = command.spawn()?;
    // The child has not been waited for, so its process ID is still its own.
    let pid = Some(Pid::from_child(&child));
    // A server that is nicer still has passed that on, and it is kept.
    if getpriority_process(pid).is_ok_and(|nice| nice < BACKGROUND_NICE) {
        let _ = setpriority_process(pid, BACKGROUND_NICE);
    }
    Ok(child)
}

/// A file's mode, for a listing.
#[cfg(test)]
pub(crate) fn mode_of(metadata: &Metadata) -> String {
    use std::os::unix::fs::PermissionsExt;
    format!("{:o}", metadata.permissions().mode())
}

/// Makes nothing under `root` writable, or everything again.
#[cfg(test)]
pub(crate) fn seal(root: &Path, sealed: bool) {
    use std::os::unix::fs::PermissionsExt;
    let (folder, file) = if sealed {
        (0o555, 0o444)
    } else {
        (0o755, 0o644)
    };
    let mut folders = vec![root.to_owned()];
    while let Some(path) = folders.pop() {
        for entry in std::fs::read_dir(&path).unwrap() {
            let entry = entry.unwrap().path();
            if entry.is_dir() {
                folders.push(entry);
            } else {
                std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(file)).unwrap();
            }
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(folder)).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn a_program_in_the_background_is_at_least_as_nice_as_asked() {
        // It runs until its standard input is closed.
        let mut child = spawn_in_background(
            Command::new("cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::null()),
        )
        .unwrap();
        let ours = getpriority_process(None).unwrap();
        let nice = getpriority_process(Some(Pid::from_child(&child))).unwrap();
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        assert_eq!(nice, ours.max(BACKGROUND_NICE));
    }

    #[test]
    fn a_program_that_ends_at_once_or_is_not_there_is_reported_as_it_is() {
        let mut child = spawn_in_background(&mut Command::new("true")).unwrap();
        assert!(child.wait().unwrap().success());
        let absent = spawn_in_background(&mut Command::new("ritornel-no-such-program"));
        assert_eq!(absent.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }
}
