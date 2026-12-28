//! The key that TheAudioDB is asked with, and where it is found.

use std::path::Path;

use ritornel_source::Error;
use ritornel_source::secret::Secret;

/// The variable that the key is read from, when Ritornel is built and when it
/// runs.
pub const KEY_VARIABLE: &str = "RITORNEL_THEAUDIODB_KEY";

/// The file in the data directory that may hold the key instead, and nothing
/// else.
pub const KEY_FILE: &str = "theaudiodb.key";

/// The file in the data directory that the server keeps the key in when a call sets
/// it.
pub const TOKEN_FILE: &str = "theaudiodb.token";

/// The key that this build was given, or empty.
const BUILT_IN: &str = match option_env!("RITORNEL_THEAUDIODB_KEY") {
    Some(key) => key,
    None => "",
};

/// The one that the service gives everybody to try it with.
const FREE: &str = "123";

/// What TheAudioDB is asked with. `Debug` does not show it.
#[derive(Debug, Clone)]
pub struct Key(Option<Secret>);

impl Key {
    /// This key, if it can be one.
    pub fn new(text: &str) -> Result<Self, Error> {
        Self(Secret::new(text)).checked()
    }

    /// Finds the key: in the environment, else in [`KEY_FILE`] or [`TOKEN_FILE`] in
    /// `data_dir`, else the one that this build was given, else the free one. So a listener's own
    /// goes before what is built in. An error is about a file or a key that cannot
    /// be used, and never says what the key is.
    pub fn find(env: impl Fn(&str) -> Option<String>, data_dir: &Path) -> Result<Self, Error> {
        Self::find_or(BUILT_IN, env, data_dir)
    }

    pub(crate) fn find_or(
        built_in: &str,
        env: impl Fn(&str) -> Option<String>,
        data_dir: &Path,
    ) -> Result<Self, Error> {
        let given = match Secret::find(KEY_VARIABLE, KEY_FILE, &env, data_dir)? {
            Some(given) => Some(given),
            None => Secret::find(KEY_VARIABLE, TOKEN_FILE, &env, data_dir)?,
        };
        Self(given.or_else(|| Secret::new(built_in))).checked()
    }

    /// It becomes a part of an address, so it may hold nothing that would lead to
    /// another.
    fn checked(self) -> Result<Self, Error> {
        let mut bytes = self.expose().bytes();
        if bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')) {
            return Ok(self);
        }
        Err(Error::source(
            "TheAudioDB's key can have only letters, digits, hyphens and underscores",
        ))
    }

    pub(crate) fn expose(&self) -> &str {
        self.0.as_ref().map_or(FREE, Secret::expose)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listeners_key_comes_first_and_the_free_one_last() {
        let dir = tempfile::tempdir().unwrap();
        let env = |name: &str| (name == KEY_VARIABLE).then(|| "env".to_owned());
        let found = |built_in: &str, is_set: bool| {
            let env = |name: &str| env(name).filter(|_| is_set);
            let key = Key::find_or(built_in, env, dir.path()).unwrap();
            key.expose().to_owned()
        };
        assert_eq!(found("", false), "123");
        assert_eq!(found("built-in", false), "built-in");
        use std::io::Write;
        for (name, text) in [(TOKEN_FILE, "call"), (KEY_FILE, "file")] {
            let mut file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            file.write_all(text.as_bytes()).unwrap();
            file.persist(dir.path().join(name)).unwrap();
            assert_eq!(found("built-in", false), text);
        }
        assert_eq!(found("built-in", true), "env");
    }

    #[test]
    fn unusable_file_is_said() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(KEY_FILE)).unwrap();
        for built_in in ["", "built-in"] {
            let refused = Key::find_or(built_in, |_| None, dir.path()).unwrap_err();
            assert!(refused.to_string().contains(KEY_FILE), "{refused}");
        }
    }

    #[test]
    fn key_that_would_change_the_address_is_refused_without_showing_it() {
        for key in [
            "../SENTINEL",
            "SENTINEL?a",
            "SENTINEL#",
            "SENT INEL",
            "SENTINEL%2F",
        ] {
            let refused = Key::find_or(key, |_| None, Path::new("")).unwrap_err();
            let shown = format!("{refused} {refused:?}");
            assert!(!shown.contains("SENT"), "{shown}");
        }
    }

    #[test]
    fn debug_does_not_show_it() {
        let key = Key::find_or("SENTINEL", |_| None, Path::new("")).unwrap();
        assert!(!format!("{key:?}").contains("SENTINEL"));
    }
}
