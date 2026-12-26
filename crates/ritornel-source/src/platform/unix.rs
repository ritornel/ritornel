//! Unix: a file's owner alone may read it when its mode says so.

use std::fs::Metadata;
use std::os::unix::fs::PermissionsExt;

/// Whether anybody but the file's owner may use it.
pub(crate) fn open_to_others(file: &Metadata) -> bool {
    file.permissions().mode() & 0o077 != 0
}

#[cfg(test)]
mod tests {
    use std::fs::{Permissions, set_permissions, write};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use crate::Error;
    use crate::secret::Secret;

    const FILE: &str = "tin-weather.key";

    fn found(dir: &Path) -> Result<Option<Secret>, Error> {
        Secret::find("TIN_WEATHER_KEY", FILE, |_| None, dir)
    }

    #[test]
    fn secret_others_can_read_is_refused_without_showing_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        // The mode is looked at before the text, which is not even UTF-8.
        write(&path, b"SENTINEL\xff").unwrap();
        for mode in [0o644, 0o640, 0o604, 0o620, 0o602, 0o610, 0o601] {
            set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            let refused = found(dir.path()).unwrap_err();
            let shown = format!("{refused} {refused:?}");
            assert!(shown.contains("chmod 600"), "{shown}");
            assert!(!shown.contains("SENTINEL"), "{shown}");
        }
    }

    #[test]
    #[allow(clippy::disallowed_methods, reason = "a thread that may never end")]
    fn pipe_is_refused_without_waiting_for_its_other_end() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join(FILE);
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let data_dir = dir.path().to_owned();
        // On a thread of its own, as a wait here would never end.
        std::thread::spawn(move || sender.send(found(&data_dir)));
        let refused = receiver.recv_timeout(std::time::Duration::from_secs(60));
        let refused = refused.unwrap().unwrap_err().to_string();
        assert!(refused.ends_with("is not a regular file"), "{refused}");
    }
}
