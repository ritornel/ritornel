//! Unix encoder lookup and process priority for background encoder children.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

use rustix::process::{Pid, getpriority_process, setpriority_process};

/// How nice a program in the background is, at least.
const BACKGROUND_NICE: i32 = 10;

/// Standard Homebrew prefixes appended to `PATH` on macOS when missing, for
/// servers started from the app bundle or `launchd` without a login shell's
/// `PATH`. Intel macOS omits `/opt/homebrew/bin` so an arm64-only install
/// cannot shadow a runnable `/usr/local/bin` encoder.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const FALLBACK_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin"];
#[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
const FALLBACK_DIRS: &[&str] = &["/usr/local/bin"];
#[cfg(not(target_os = "macos"))]
const FALLBACK_DIRS: &[&str] = &[];

/// Default search path used by POSIX `execvp` when `PATH` is unset.
const DEFAULT_PATH_DIRS: &[&str] = &["/usr/bin", "/bin"];

/// Builds a [`Command`] for an external encoder program.
///
/// Preserves native `PATH` search order and semantics; on macOS, appends
/// missing standard Homebrew binary directories to the child's `PATH`.
pub(crate) fn encoder_command(program: &str) -> Command {
    command_with_fallback(program, std::env::var_os("PATH").as_deref(), FALLBACK_DIRS)
}

/// A program here opens no window of its own.
pub(crate) fn hide(_command: &mut Command) {}

fn command_with_fallback(
    program: &str,
    path_env: Option<&OsStr>,
    fallback_dirs: &[impl AsRef<Path>],
) -> Command {
    let mut cmd = Command::new(program);
    if let Some(path) = augmented_path(path_env, fallback_dirs) {
        cmd.env("PATH", path);
    }
    cmd
}

fn augmented_path(
    path_env: Option<&OsStr>,
    fallback_dirs: &[impl AsRef<Path>],
) -> Option<OsString> {
    if fallback_dirs.is_empty() {
        return None;
    }
    let mut dirs: Vec<PathBuf> = match path_env {
        Some(path) => std::env::split_paths(path).collect(),
        None => DEFAULT_PATH_DIRS.iter().map(PathBuf::from).collect(),
    };
    let before = dirs.len();
    for dir in fallback_dirs {
        let dir = dir.as_ref();
        if !dirs.iter().any(|existing| existing == dir) {
            dirs.push(dir.to_path_buf());
        }
    }
    if dirs.len() == before {
        return None;
    }
    std::env::join_paths(dirs).ok()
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
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Stdio;

    fn script(path: &Path, label: &str, mode: u32) {
        std::fs::write(path, format!("#!/bin/sh\nprintf '%s' '{label}'\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn stdout_of(mut cmd: Command) -> String {
        let out = cmd.stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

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

    #[test]
    fn missing_encoder_falls_back_in_order_including_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let path_dir = root.path().join("path-bin");
        let first_fb = root.path().join("homebrew-arm64");
        let second_fb = root.path().join("homebrew-intel");
        let cellar = root.path().join("cellar");
        for dir in [&path_dir, &first_fb, &second_fb, &cellar] {
            std::fs::create_dir(dir).unwrap();
        }
        script(&cellar.join("enc-a"), "first-fallback", 0o755);
        symlink(cellar.join("enc-a"), first_fb.join("enc-a")).unwrap();
        script(&second_fb.join("enc-a"), "second-fallback", 0o755);
        script(&second_fb.join("enc-b"), "second-fallback", 0o755);

        let fallbacks = [first_fb.as_path(), second_fb.as_path()];
        let base_path = std::env::join_paths([path_dir.as_path()]).unwrap();
        assert_eq!(
            stdout_of(command_with_fallback(
                "enc-a",
                Some(base_path.as_os_str()),
                &fallbacks,
            )),
            "first-fallback"
        );
        assert_eq!(
            stdout_of(command_with_fallback(
                "enc-b",
                Some(base_path.as_os_str()),
                &fallbacks,
            )),
            "second-fallback"
        );

        let mut missing = command_with_fallback(
            "ritornel-no-such-encoder",
            Some(base_path.as_os_str()),
            &fallbacks,
        );
        assert_eq!(
            spawn_hidden(&mut missing).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn earlier_runnable_path_entry_wins_and_non_executable_does_not_mask() {
        let root = tempfile::tempdir().unwrap();
        let path_a = root.path().join("path-a");
        let path_b = root.path().join("path-b");
        let fallback = root.path().join("fallback");
        for dir in [&path_a, &path_b, &fallback] {
            std::fs::create_dir(dir).unwrap();
        }
        script(&path_a.join("enc"), "non-exec", 0o644);
        script(&fallback.join("enc"), "fallback", 0o755);

        let fallbacks = [fallback.as_path()];
        let base_path = std::env::join_paths([path_a.as_path(), path_b.as_path()]).unwrap();
        assert_eq!(
            stdout_of(command_with_fallback(
                "enc",
                Some(base_path.as_os_str()),
                &fallbacks,
            )),
            "fallback"
        );

        script(&path_b.join("enc"), "path-b", 0o755);
        assert_eq!(
            stdout_of(command_with_fallback(
                "enc",
                Some(base_path.as_os_str()),
                &fallbacks,
            )),
            "path-b"
        );
    }

    #[test]
    fn unset_and_empty_path_entries_preserve_native_search_order() {
        let root = tempfile::tempdir().unwrap();
        let path_a = root.path().join("path-a");
        let fallback = root.path().join("fallback");
        for dir in [&path_a, &fallback] {
            std::fs::create_dir(dir).unwrap();
        }
        script(&fallback.join("enc"), "fallback", 0o755);

        let fallbacks = [fallback.as_path()];
        let unset = augmented_path(None, &fallbacks).unwrap();
        assert_eq!(
            std::env::split_paths(&unset).collect::<Vec<_>>(),
            vec![
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                fallback.clone(),
            ]
        );
        assert_eq!(
            stdout_of(command_with_fallback("enc", None, &fallbacks)),
            "fallback"
        );

        let leading_empty = std::env::join_paths([Path::new(""), path_a.as_path()]).unwrap();
        let aug_empty = augmented_path(Some(leading_empty.as_os_str()), &fallbacks).unwrap();
        assert_eq!(
            std::env::split_paths(&aug_empty).collect::<Vec<_>>(),
            vec![PathBuf::from(""), path_a, fallback]
        );
    }

    #[test]
    fn present_or_empty_fallbacks_leave_path_untouched() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        let fallbacks = [first.as_path(), second.as_path()];
        let already = std::env::join_paths(fallbacks).unwrap();
        assert_eq!(augmented_path(Some(already.as_os_str()), &fallbacks), None);

        let no_fallbacks: [&Path; 0] = [];
        assert_eq!(
            augmented_path(Some(already.as_os_str()), &no_fallbacks),
            None
        );
    }
}
