//! The keys that Fanart.tv is asked with, and where they are found.

use std::path::Path;

use ritornel_source::Error;
use ritornel_source::secret::Secret;

/// The variable that Ritornel's own key is read from, when it is built and when
/// it runs.
pub const KEY_VARIABLE: &str = "RITORNEL_FANARTTV_KEY";

/// The file in the data directory that may hold that key instead, and nothing
/// else.
pub const KEY_FILE: &str = "fanarttv.key";

/// The file in the data directory that the server keeps that key in when a call sets
/// it.
pub const TOKEN_FILE: &str = "fanarttv.token";

/// The variable that a listener's personal key is read from.
pub const CLIENT_KEY_VARIABLE: &str = "RITORNEL_FANARTTV_CLIENT_KEY";

/// The file in the data directory that may hold the personal key instead, and
/// nothing else.
pub const CLIENT_KEY_FILE: &str = "fanarttv.client-key";

/// The key that this build was given, or empty.
const BUILT_IN: &str = match option_env!("RITORNEL_FANARTTV_KEY") {
    Some(key) => key,
    None => "",
};

/// What Fanart.tv is asked with. `Debug` shows neither key.
#[derive(Debug, Clone)]
pub struct Key {
    /// The program's, without which it answers nothing.
    pub(crate) project: Secret,
    /// The listener's own, which gives them new pictures sooner.
    pub(crate) personal: Option<Secret>,
}

impl Key {
    /// Finds the program's key: in the environment, else in [`KEY_FILE`] or
    /// [`TOKEN_FILE`] in `data_dir`, else the one that this build was given. So a
    /// listener's own goes before what is built in. The personal one is looked for in
    /// the environment and in [`CLIENT_KEY_FILE`]. `None` if there is no key to ask
    /// with. An error is about a file that cannot be used, and never says what is in it.
    pub fn find(
        env: impl Fn(&str) -> Option<String>,
        data_dir: &Path,
    ) -> Result<Option<Self>, Error> {
        Self::find_or(BUILT_IN, env, data_dir)
    }

    fn find_or(
        built_in: &str,
        env: impl Fn(&str) -> Option<String>,
        data_dir: &Path,
    ) -> Result<Option<Self>, Error> {
        let given = match Secret::find(KEY_VARIABLE, KEY_FILE, &env, data_dir)? {
            Some(given) => Some(given),
            None => Secret::find(KEY_VARIABLE, TOKEN_FILE, &env, data_dir)?,
        };
        let Some(project) = given.or_else(|| Secret::new(built_in)) else {
            return Ok(None);
        };
        let personal = Secret::find(CLIENT_KEY_VARIABLE, CLIENT_KEY_FILE, &env, data_dir)?;
        Ok(Some(Self { project, personal }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes a file that its owner alone may read.
    fn write_key(dir: &Path, file: &str, text: &str) {
        use std::io::Write;
        let mut of = tempfile::NamedTempFile::new_in(dir).unwrap();
        of.write_all(text.as_bytes()).unwrap();
        of.persist(dir.join(file)).unwrap();
    }

    fn exposed(key: &Key) -> (&str, Option<&str>) {
        (
            key.project.expose(),
            key.personal.as_ref().map(Secret::expose),
        )
    }

    #[test]
    fn listeners_key_comes_before_that_of_the_build() {
        let dir = tempfile::tempdir().unwrap();
        let env = |name: &str| (name == KEY_VARIABLE).then(|| "env".to_owned());
        let project = |built_in: &str, is_set: bool| {
            let env = |name: &str| env(name).filter(|_| is_set);
            let found = Key::find_or(built_in, env, dir.path());
            exposed(&found.unwrap().unwrap()).0.to_owned()
        };
        assert_eq!(project("built in", false), "built in");
        write_key(dir.path(), TOKEN_FILE, "call\n");
        assert_eq!(project("built in", false), "call");
        write_key(dir.path(), KEY_FILE, "file\n");
        assert_eq!(project("built in", false), "file");
        assert_eq!(project("built in", true), "env");
    }

    #[test]
    fn personal_key_goes_beside_the_other() {
        let dir = tempfile::tempdir().unwrap();
        write_key(dir.path(), CLIENT_KEY_FILE, "file");
        let env = |name: &str| (name == CLIENT_KEY_VARIABLE).then(|| "env".to_owned());
        let found = Key::find_or("ours", env, dir.path()).unwrap().unwrap();
        assert_eq!(exposed(&found), ("ours", Some("env")));
        let found = Key::find_or("ours", |_| None, dir.path()).unwrap().unwrap();
        assert_eq!(exposed(&found), ("ours", Some("file")));
        // Alone it is not enough.
        let alone = Key::find_or("", env, dir.path()).unwrap();
        assert!(alone.is_none());
    }

    #[test]
    fn unusable_file_is_said() {
        for file in [KEY_FILE, CLIENT_KEY_FILE] {
            let dir = tempfile::tempdir().unwrap();
            let env = |name: &str| {
                (name == KEY_VARIABLE && file == CLIENT_KEY_FILE).then(|| "env".to_owned())
            };
            std::fs::create_dir(dir.path().join(file)).unwrap();
            let refused = Key::find_or("built in", env, dir.path()).unwrap_err();
            assert!(refused.to_string().contains(file), "{refused}");
        }
    }

    #[test]
    fn debug_shows_neither() {
        let secret = Secret::new("SENTINEL").unwrap();
        let key = Key {
            project: secret.clone(),
            personal: Some(secret),
        };
        assert!(!format!("{key:?}").contains("SENTINEL"));
    }
}
