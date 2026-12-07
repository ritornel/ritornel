//! The API key and secret: where they are found, and how they are kept out
//! of sight.
//!
//! Both come from the environment, as `RITORNEL_LASTFM_API_KEY` and
//! `RITORNEL_LASTFM_API_SECRET`, and never from the command line, where
//! other users of the machine could see them. `scrobl`'s own tool reads the
//! key as `SCROBL_API_KEY`, so `SCROBL_API_KEY` and `SCROBL_API_SECRET` are
//! still read where Ritornel's pair is not set. A server that something
//! else starts, such as the desktop app, may not have the environment of a
//! shell, so the two can also be in a file in the data directory, which
//! must be readable by its owner alone.

use std::io::Read;
use std::path::Path;

use scrobl::{ApiKey, ApiSecret};

/// The variable the API key is read from.
pub const KEY_VARIABLE: &str = "RITORNEL_LASTFM_API_KEY";

/// The variable the API secret is read from.
pub const SECRET_VARIABLE: &str = "RITORNEL_LASTFM_API_SECRET";

/// The names the key and the secret are read from, as pairs, the first
/// whole pair winning: Ritornel's own, then those of `scrobl`'s tool. A key
/// under one pair's name is never sent with a secret under the other's.
const NAMES: [(&str, &str); 2] = [
    (KEY_VARIABLE, SECRET_VARIABLE),
    ("SCROBL_API_KEY", "SCROBL_API_SECRET"),
];

/// The file in the data directory that may hold both instead, one
/// `NAME=value` a line, with the names above.
pub const CREDENTIALS_FILE: &str = "lastfm.env";

/// The API key and secret. Neither has `Display`, and `Debug` is redacted.
#[derive(Debug, Clone)]
pub struct ApiCredentials {
    key: ApiKey,
    secret: ApiSecret,
}

impl ApiCredentials {
    /// Made from the two values.
    pub fn new(key: impl Into<String>, secret: impl Into<String>) -> Self {
        Self {
            key: ApiKey::new(key),
            secret: ApiSecret::new(secret),
        }
    }

    /// The key and the secret, where `get` has both under one pair of
    /// their names, blank values aside.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let value = |name| {
            get(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        NAMES
            .into_iter()
            .find_map(|(key, secret)| Some(Self::new(value(key)?, value(secret)?)))
    }

    /// Finds the key and the secret: in the environment when both are set
    /// there, otherwise in [`CREDENTIALS_FILE`] in `data_dir`. `None` when
    /// neither has both. A file that others may read, or that cannot be
    /// read, is an error whose text names the file and never what is in it.
    pub fn find(
        env: impl Fn(&str) -> Option<String>,
        data_dir: &Path,
    ) -> Result<Option<Self>, String> {
        if let Some(found) = Self::from_env(env) {
            return Ok(Some(found));
        }
        let path = data_dir.join(CREDENTIALS_FILE);
        let unreadable =
            |error: std::io::Error| format!("cannot read {}: {}", path.display(), error.kind());
        let mut file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unreadable(error)),
        };
        let metadata = file.metadata().map_err(unreadable)?;
        if !metadata.is_file() {
            return Err(format!("{} must be a regular file", path.display()));
        }
        crate::platform::check_private(&path, &metadata)?;
        let mut text = String::new();
        file.read_to_string(&mut text).map_err(unreadable)?;
        let mut values = std::collections::HashMap::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((name, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            let value = ['"', '\'']
                .into_iter()
                .find_map(|quote| value.strip_prefix(quote)?.strip_suffix(quote))
                .unwrap_or(value)
                .to_owned();
            let name = name.trim().trim_start_matches("export ").trim();
            values.insert(name.to_owned(), value);
        }
        Ok(Self::from_env(|name| values.get(name).cloned()))
    }

    pub(crate) fn into_parts(self) -> (ApiKey, ApiSecret) {
        (self.key, self.secret)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A folder of its own for each test, even for two that start at the
    /// same instant in parallel.
    pub(crate) fn dir() -> std::path::PathBuf {
        tempfile::Builder::new()
            .prefix("ritornel-lastfm-credentials-")
            .tempdir()
            .unwrap()
            .keep()
    }

    #[test]
    fn the_environment_wins_and_a_file_is_the_fallback() {
        let dir = dir();
        let none = |_: &str| None;
        assert!(ApiCredentials::find(none, &dir).unwrap().is_none());

        let path = dir.join(CREDENTIALS_FILE);
        std::fs::write(
            &path,
            "# Last.fm\nSCROBL_API_KEY='SENTINEL_KEY'\nexport SCROBL_API_SECRET=\"SENTINEL_SECRET\"\n",
        )
        .unwrap();
        crate::platform::close_to_others(&path);
        let found = ApiCredentials::find(none, &dir).unwrap().unwrap();
        let (key, secret) = found.clone().into_parts();
        assert_eq!(
            (key.expose(), secret.expose()),
            ("SENTINEL_KEY", "SENTINEL_SECRET")
        );
        assert!(!format!("{found:?}").contains("SENTINEL"));

        let env = |name: &str| Some(format!("ENV_{name}"));
        let (key, _) = ApiCredentials::find(env, &dir)
            .unwrap()
            .unwrap()
            .into_parts();
        assert_eq!(key.expose(), "ENV_RITORNEL_LASTFM_API_KEY");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ritornel_names_win_over_scrobl_names() {
        let both = |name: &str| Some(name.to_owned());
        let (key, secret) = ApiCredentials::from_env(both).unwrap().into_parts();
        assert_eq!(
            (key.expose(), secret.expose()),
            (KEY_VARIABLE, SECRET_VARIABLE)
        );
        let scrobl = |name: &str| name.starts_with("SCROBL_").then(|| name.to_owned());
        let (key, secret) = ApiCredentials::from_env(scrobl).unwrap().into_parts();
        assert_eq!(
            (key.expose(), secret.expose()),
            ("SCROBL_API_KEY", "SCROBL_API_SECRET")
        );
    }

    /// What `from_env` finds in `vars`, as plain text.
    fn found(vars: &[(&str, &str)]) -> Option<(String, String)> {
        let get = |name: &str| {
            (vars.iter())
                .find(|(n, _)| *n == name)
                .map(|(_, value)| (*value).to_owned())
        };
        let (key, secret) = ApiCredentials::from_env(get)?.into_parts();
        Some((key.expose().to_owned(), secret.expose().to_owned()))
    }

    fn pair(key: &str, secret: &str) -> Option<(String, String)> {
        Some((key.to_owned(), secret.to_owned()))
    }

    #[test]
    fn a_blank_name_falls_back_to_the_whole_other_pair() {
        let scrobl = [
            ("SCROBL_API_KEY", "OLD_KEY"),
            ("SCROBL_API_SECRET", "OLD_SECRET"),
        ];
        for blank in ["", "  \t"] {
            let vars = [
                (KEY_VARIABLE, "NEW_KEY"),
                (SECRET_VARIABLE, blank),
                scrobl[0],
                scrobl[1],
            ];
            assert_eq!(found(&vars), pair("OLD_KEY", "OLD_SECRET"));
            let vars = [
                (KEY_VARIABLE, blank),
                (SECRET_VARIABLE, "NEW_SECRET"),
                scrobl[0],
                scrobl[1],
            ];
            assert_eq!(found(&vars), pair("OLD_KEY", "OLD_SECRET"));
        }
        assert_eq!(
            found(&[
                (KEY_VARIABLE, " NEW_KEY "),
                (SECRET_VARIABLE, " NEW_SECRET\n")
            ]),
            pair("NEW_KEY", "NEW_SECRET")
        );
    }

    #[test]
    fn a_key_never_pairs_with_the_other_names_secret() {
        assert_eq!(
            found(&[
                (KEY_VARIABLE, "NEW_KEY"),
                ("SCROBL_API_SECRET", "OLD_SECRET")
            ]),
            None
        );
        assert_eq!(
            found(&[
                ("SCROBL_API_KEY", "OLD_KEY"),
                (SECRET_VARIABLE, "NEW_SECRET")
            ]),
            None
        );
        assert_eq!(
            found(&[
                (KEY_VARIABLE, "NEW_KEY"),
                (SECRET_VARIABLE, " "),
                ("SCROBL_API_SECRET", "OLD")
            ]),
            None
        );
    }

    #[test]
    fn half_a_pair_in_the_environment_leaves_the_file_whole() {
        let dir = dir();
        let path = dir.join(CREDENTIALS_FILE);
        std::fs::write(
            &path,
            format!("{KEY_VARIABLE}=FILE_KEY\n{SECRET_VARIABLE}='FILE_SECRET'\n"),
        )
        .unwrap();
        crate::platform::close_to_others(&path);
        for half in [KEY_VARIABLE, SECRET_VARIABLE, "SCROBL_API_SECRET"] {
            let env = |name: &str| (name == half).then(|| "ENV_HALF".to_owned());
            let (key, secret) = ApiCredentials::find(env, &dir)
                .unwrap()
                .unwrap()
                .into_parts();
            assert_eq!((key.expose(), secret.expose()), ("FILE_KEY", "FILE_SECRET"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
