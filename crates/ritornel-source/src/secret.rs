//! A credential that a listener gives for a service: where it is found, and
//! how it is kept out of sight.
//!
//! It comes from the environment, and never from the command line, where
//! other users of the machine could see it. A server that something else
//! starts may not have the environment of a shell, so it can also be in a file
//! in the data directory, which its owner alone may read.

use std::fmt;
use std::io::{ErrorKind, Read};
use std::path::Path;

use crate::Error;
use crate::platform::open_to_others;

/// The most that a file with one may hold. A credential is some 40 letters.
const MOST_BYTES: u64 = 1024;

/// A credential. It has no `Display`, and `Debug` does not show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// The credential in this text. A blank one is none, and a byte-order mark
    /// that an editor left before it is no part of it.
    pub fn new(text: &str) -> Option<Self> {
        let secret = text.trim_start_matches('\u{feff}').trim();
        (!secret.is_empty()).then(|| Self(secret.to_owned()))
    }

    /// Finds one: in the environment when `variable` is set there, otherwise in
    /// `file` in `data_dir`. `None` if the listener has given none. An error is
    /// about a file that cannot be used, and names it and never what is in it.
    pub fn find(
        variable: &str,
        file: &str,
        env: impl Fn(&str) -> Option<String>,
        data_dir: &Path,
    ) -> Result<Option<Self>, Error> {
        if let Some(secret) = env(variable).and_then(|text| Self::new(&text)) {
            return Ok(Some(secret));
        }
        let path = data_dir.join(file);
        // `Debug` keeps an odd path on one line.
        let unusable = |why: &str| Error::source(format!("{path:?} {why}"));
        let unread = |error: std::io::Error| unusable(&format!("cannot be read: {}", error.kind()));
        // Looked at before it is opened: opening a pipe would wait for its
        // other end.
        match std::fs::metadata(&path) {
            Ok(file) if file.is_file() => {}
            Ok(_) => return Err(unusable("is not a regular file")),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unread(error)),
        }
        let file = std::fs::File::open(&path).map_err(unread)?;
        if open_to_others(&file.metadata().map_err(unread)?) {
            return Err(unusable("is open to other users: run chmod 600 on it"));
        }
        let mut text = Vec::new();
        file.take(MOST_BYTES + 1)
            .read_to_end(&mut text)
            .map_err(unread)?;
        if text.len() as u64 > MOST_BYTES {
            return Err(unusable("is too large to be a credential"));
        }
        let text = String::from_utf8(text).map_err(|_| unusable("is not text"))?;
        Ok(Self::new(&text))
    }

    /// The credential itself, to send to its service and nowhere else.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "tin-weather.key";

    /// Writes a file that its owner alone may read.
    fn write_secret(dir: &Path, text: &[u8]) {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new_in(dir).unwrap();
        file.write_all(text).unwrap();
        file.persist(dir.join(FILE)).unwrap();
    }

    fn in_file(dir: &Path) -> Result<Option<Secret>, Error> {
        Secret::find("TIN_WEATHER_KEY", FILE, |_| None, dir)
    }

    #[test]
    fn environment_wins_over_the_file() {
        let dir = tempfile::tempdir().unwrap();
        write_secret(dir.path(), b"\xef\xbb\xbfFILE\r\n");
        let found = |value: &str| {
            let env = |name: &str| (name == "TIN_WEATHER_KEY").then(|| value.to_owned());
            let found = Secret::find("TIN_WEATHER_KEY", FILE, env, dir.path());
            found.unwrap().unwrap().expose().to_owned()
        };
        assert_eq!(found(" ENV "), "ENV");
        assert_eq!(found("  "), "FILE");
    }

    #[test]
    fn neither_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(in_file(dir.path()), Ok(None));
        write_secret(dir.path(), "\u{feff} \n".as_bytes());
        assert_eq!(in_file(dir.path()), Ok(None));
    }

    #[test]
    fn unusable_file_is_named_and_not_quoted() {
        let dir = tempfile::tempdir().unwrap();
        // `$` is in no random folder name, which the error holds too.
        let most = "$".repeat(1024);
        write_secret(dir.path(), most.as_bytes());
        assert_eq!(in_file(dir.path()), Ok(Secret::new(&most)));
        for (text, why) in [
            (
                "$".repeat(1025).into_bytes(),
                "is too large to be a credential",
            ),
            (b"$$$\xff".to_vec(), "is not text"),
        ] {
            write_secret(dir.path(), &text);
            let refused = in_file(dir.path()).unwrap_err().to_string();
            assert!(refused.ends_with(why), "{refused}");
            assert!(refused.contains(FILE), "{refused}");
            assert!(!refused.contains("$$"), "{refused}");
        }
        std::fs::remove_file(dir.path().join(FILE)).unwrap();
        std::fs::create_dir(dir.path().join(FILE)).unwrap();
        let refused = in_file(dir.path()).unwrap_err().to_string();
        assert!(refused.ends_with("is not a regular file"), "{refused}");
    }

    #[test]
    fn debug_does_not_show_it() {
        let secret = Secret::new("SENTINEL").unwrap();
        assert_eq!(format!("{secret:?}"), "Secret(..)");
    }
}
