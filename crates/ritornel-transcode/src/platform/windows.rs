//! Windows encoder lookup and process creation flags for hidden/background children.

use std::process::{Child, Command};

/// `BELOW_NORMAL_PRIORITY_CLASS`: run below interactive programs.
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
/// `CREATE_NO_WINDOW`: start a console program with no console window.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Builds a [`Command`] for an external encoder program on `PATH`.
pub(crate) fn encoder_command(program: &str) -> Command {
    Command::new(program)
}

/// Has `command` start with no console window of its own, however it is
/// started.
pub(crate) fn hide(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(CREATE_NO_WINDOW);
}

/// Starts `command` with no console window of its own: a console program
/// started by one without a console, as the background service is, gets one
/// unless told not to. This replaces any creation flags the command was given.
pub(crate) fn spawn_hidden(command: &mut Command) -> std::io::Result<Child> {
    use std::os::windows::process::CommandExt;
    command.creation_flags(CREATE_NO_WINDOW).spawn()
}

/// Starts `command` at a lower priority than the programs a person is
/// using, and with no console window. This replaces any creation flags the
/// command was given.
pub(crate) fn spawn_in_background(command: &mut Command) -> std::io::Result<Child> {
    use std::os::windows::process::CommandExt;
    command
        .creation_flags(BELOW_NORMAL_PRIORITY_CLASS | CREATE_NO_WINDOW)
        .spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_in_the_background_is_below_normal_priority() {
        // A module path from PowerShell 7, when the tests run in it, would
        // only confuse Windows PowerShell.
        let done = spawn_in_background(
            Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command"])
                .arg("(Get-Process -Id $PID).PriorityClass")
                .env_remove("PSModulePath")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped()),
        )
        .unwrap()
        .wait_with_output()
        .unwrap();
        assert!(done.status.success(), "{done:?}");
        assert_eq!(
            String::from_utf8_lossy(&done.stdout).trim(),
            "BelowNormal",
            "{done:?}"
        );
    }
}
