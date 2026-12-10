//! Unix process priority for background encoder children.

use std::process::{Child, Command};

use rustix::process::{Pid, getpriority_process, setpriority_process};

/// How nice a program in the background is, at least.
const BACKGROUND_NICE: i32 = 10;

/// Builds a [`Command`] for an external encoder program, checking standard
/// Homebrew prefixes on macOS when launched outside a shell `PATH`.
pub(crate) fn encoder_command(program: &str) -> Command {
    #[cfg(target_os = "macos")]
    {
        if !on_path(program) {
            for prefix in ["/opt/homebrew/bin", "/usr/local/bin"] {
                let candidate = std::path::Path::new(prefix).join(program);
                if candidate.is_file() {
                    return Command::new(candidate);
                }
            }
        }
    }
    Command::new(program)
}

#[cfg(target_os = "macos")]
fn on_path(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(program).is_file())
}

/// Returns a [`Command`] for macOS CoreAudio's built-in `afconvert` AAC encoder
/// when available on this system.
pub(crate) fn aac_command() -> Option<Command> {
    #[cfg(target_os = "macos")]
    {
        let path = std::path::Path::new("/usr/bin/afconvert");
        if path.is_file() {
            return Some(Command::new(path));
        }
    }
    None
}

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
