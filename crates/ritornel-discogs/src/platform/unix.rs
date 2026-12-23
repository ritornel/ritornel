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

    use crate::token::{NoToken, TOKEN_FILE, Token};

    #[test]
    fn token_others_can_read_is_refused_without_showing_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(TOKEN_FILE);
        // The mode is looked at before the text, which is not even UTF-8.
        write(&path, b"SENTINEL\xff").unwrap();
        for mode in [0o644, 0o640, 0o604, 0o620, 0o602, 0o610, 0o601] {
            set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            let refused = Token::find(|_| None, dir.path()).unwrap_err();
            assert!(matches!(refused, NoToken::Unusable(_)));
            let shown = format!("{refused} {refused:?}");
            assert!(shown.contains("chmod 600"), "{shown}");
            assert!(!shown.contains("SENTINEL"), "{shown}");
        }
    }

    #[test]
    fn pipe_is_refused_without_waiting_for_its_other_end() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join(TOKEN_FILE);
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let (sender, found) = std::sync::mpsc::sync_channel(1);
        let data_dir = dir.path().to_owned();
        // On a thread of its own, as a wait here would never end.
        std::thread::spawn(move || sender.send(Token::find(|_| None, &data_dir)));
        let found = found.recv_timeout(std::time::Duration::from_secs(60));
        let refused = found.unwrap().unwrap_err().to_string();
        assert!(refused.ends_with("is not a regular file"), "{refused}");
    }
}
