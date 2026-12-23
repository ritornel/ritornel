//! The listener's personal access token: where it is found, and how it is
//! kept out of sight.
//!
//! It comes from the environment, and never from the command line, where
//! other users of the machine could see it. A server that something else
//! starts may not have the environment of a shell, so the token can also be
//! in a file in the data directory, which its owner alone may read.

use std::fmt;
use std::io::{ErrorKind, Read};
use std::path::Path;

/// The variable the token is read from.
pub const TOKEN_VARIABLE: &str = "RITORNEL_DISCOGS_TOKEN";

/// The file in the data directory that may hold the token instead, and
/// nothing else.
pub const TOKEN_FILE: &str = "discogs.token";

/// A personal access token. It has no `Display`, and `Debug` does not show
/// it.
#[derive(Clone)]
pub struct Token(String);

/// Why there is no token, and so nothing to ask Discogs with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoToken {
    /// The listener has given none.
    Missing,
    /// The file cannot be used. The text names the file and never what is in
    /// it.
    Unusable(String),
}

impl Token {
    /// Finds the token: in the environment when it is set there, otherwise
    /// in [`TOKEN_FILE`] in `data_dir`. A blank one is none.
    pub fn find(env: impl Fn(&str) -> Option<String>, data_dir: &Path) -> Result<Self, NoToken> {
        let from = |text: String| {
            let token = text.trim();
            (!token.is_empty()).then(|| Self(token.to_owned()))
        };
        if let Some(token) = env(TOKEN_VARIABLE).and_then(from) {
            return Ok(token);
        }
        let path = data_dir.join(TOKEN_FILE);
        // `Debug` keeps an odd path on one line.
        let unusable = |why: &str| NoToken::Unusable(format!("{path:?} {why}"));
        let unread = |error: std::io::Error| unusable(&format!("cannot be read: {}", error.kind()));
        let mut file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Err(NoToken::Missing),
            Err(error) => return Err(unread(error)),
        };
        let metadata = file.metadata().map_err(unread)?;
        if !metadata.is_file() {
            return Err(unusable("is not a regular file"));
        }
        if crate::platform::others_can_read(&metadata) {
            return Err(unusable("can be read by other users: run chmod 600 on it"));
        }
        let mut text = String::new();
        file.read_to_string(&mut text).map_err(unread)?;
        from(text).ok_or(NoToken::Missing)
    }

    /// The header that a request carries it in.
    pub(crate) fn authorization(&self) -> String {
        format!("Discogs token={}", self.0)
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

impl fmt::Display for NoToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => write!(
                f,
                "Discogs cannot be asked without a token: set {TOKEN_VARIABLE}, or put it in \
                 {TOKEN_FILE} in the data directory"
            ),
            Self::Unusable(why) => write!(f, "Discogs cannot be asked: {why}"),
        }
    }
}

impl std::error::Error for NoToken {}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes a token file that its owner alone may read.
    fn write_token(dir: &Path, text: &str) {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new_in(dir).unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file.persist(dir.join(TOKEN_FILE)).unwrap();
    }

    #[test]
    fn environment_wins_over_the_file() {
        let dir = tempfile::tempdir().unwrap();
        write_token(dir.path(), "FILE_SENTINEL\n");
        let found = |value: Option<&str>| {
            let env = |name: &str| value.filter(|_| name == TOKEN_VARIABLE).map(str::to_owned);
            Token::find(env, dir.path()).unwrap().authorization()
        };
        assert_eq!(found(Some(" ENV_SENTINEL ")), "Discogs token=ENV_SENTINEL");
        assert_eq!(found(None), "Discogs token=FILE_SENTINEL");
        assert_eq!(found(Some("  ")), "Discogs token=FILE_SENTINEL");
    }

    #[test]
    fn no_token_is_said_plainly() {
        let dir = tempfile::tempdir().unwrap();
        let missing = Token::find(|_| None, dir.path()).unwrap_err();
        assert_eq!(missing, NoToken::Missing);
        assert_eq!(
            missing.to_string(),
            "Discogs cannot be asked without a token: set RITORNEL_DISCOGS_TOKEN, or put it in \
             discogs.token in the data directory"
        );
        write_token(dir.path(), " \n");
        let blank = Token::find(|_| None, dir.path()).unwrap_err();
        assert_eq!(blank, NoToken::Missing);
    }

    #[test]
    fn unusable_file_is_named_and_not_quoted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(TOKEN_FILE)).unwrap();
        let unusable = Token::find(|_| None, dir.path()).unwrap_err();
        assert!(unusable.to_string().contains(TOKEN_FILE), "{unusable}");
        assert!(matches!(unusable, NoToken::Unusable(_)));
    }

    #[test]
    fn debug_does_not_show_the_token() {
        let token = Token("SENTINEL".to_owned());
        assert_eq!(format!("{token:?}"), "Token(..)");
    }
}
