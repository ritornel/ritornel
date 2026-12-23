//! Unix: a file's owner alone may read it when its mode says so.

use std::fs::Metadata;
use std::os::unix::fs::PermissionsExt;

/// Whether anybody but the file's owner may use it.
pub(crate) fn others_can_read(file: &Metadata) -> bool {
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
        for mode in [0o644, 0o640, 0o604] {
            set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            let refused = Token::find(|_| None, dir.path()).unwrap_err();
            assert!(matches!(refused, NoToken::Unusable(_)));
            let shown = format!("{refused} {refused:?}");
            assert!(shown.contains("chmod 600"), "{shown}");
            assert!(!shown.contains("SENTINEL"), "{shown}");
        }
    }
}
