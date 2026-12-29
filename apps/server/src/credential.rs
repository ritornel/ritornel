//! The credential file: the local owner's session token, in a file in the
//! data directory that only the OS user can read. A program on this machine
//! that can read it, such as `ritornelctl`, holds a `full` session. See
//! "Local credentials, sessions, and tokens" in docs/internals/linking.md.
//!
//! `server.db` keeps only the token's hash, so the file is the one place the
//! token is. If the file is lost or holds a different token, the server
//! revokes that session and issues a new one. That gives away nothing:
//! whoever could remove the file could also have read it.

use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ritornel_contract::Id;
use ritornel_engine::{Client, ServerStore, SessionToken, SubjectKind};
use subtle::ConstantTimeEq;

use crate::error::io_error;
use crate::session::{Caller, SessionGrant};
use crate::{Error, platform};

/// What [`ensure`] found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Credential {
    /// First start: the token that came with the new identity was written.
    Issued,
    /// The file holds the local credential. Nothing was changed.
    Kept,
    /// The file was missing or not the local credential. The old session was
    /// revoked and a new token written.
    Replaced,
}

impl Credential {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Issued => "issued",
            Self::Kept => "kept",
            Self::Replaced => "replaced",
        }
    }
}

/// What a running server checks a presented token against: the SHA-256 of
/// the local credential's token, never the token. It is taken once, when
/// the server starts, so checking a credential reads no file and no
/// database. The server is the only writer of sessions, so what it loaded
/// stays true until it issues or revokes one, and that goes through here.
///
/// With it is the public ID of the session the credential holds: the client
/// that a command sent with this credential is recorded as.
#[derive(Clone)]
pub(crate) struct Verifier {
    hash: [u8; 32],
    session: Option<Id>,
}

impl Verifier {
    fn of(token: &SessionToken, store: &ServerStore) -> Result<Self, Error> {
        Ok(Self {
            hash: token.hash(),
            session: store.local_session()?,
        })
    }

    /// Whether `token` is the local credential. The two hashes are compared
    /// in the same time wherever they first differ.
    pub(crate) fn accepts(&self, token: &SessionToken) -> bool {
        token.hash().ct_eq(&self.hash).into()
    }

    /// The local owner as the caller of what the credential is presented
    /// for.
    pub(crate) fn caller(&self) -> Caller {
        Caller {
            client: self.session.map(|session| Client {
                session,
                kind: SubjectKind::Person,
            }),
            grant: SessionGrant::OWNER,
        }
    }
}

impl fmt::Debug for Verifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Verifier(<redacted>)")
    }
}

/// Makes the file at `path` hold a token that `store` accepts as the local
/// credential, and returns what to check a presented token against.
/// `issued` is the token from a first start, if this is one.
pub(crate) fn ensure(
    store: &ServerStore,
    path: &Path,
    issued: Option<SessionToken>,
) -> Result<(Credential, Verifier), Error> {
    if let Some(token) = issued {
        write(path, &token, &AtomicBool::new(false)).map_err(io_error("write", path))?;
        return Ok((Credential::Issued, Verifier::of(&token, store)?));
    }
    if let Some(token) = read(path)?
        && store.is_local_credential(&token)?
    {
        return Ok((Credential::Kept, Verifier::of(&token, store)?));
    }
    let token = reissue(store, path)?;
    Ok((Credential::Replaced, Verifier::of(&token, store)?))
}

/// The token in the file, if the file holds one that can still be trusted.
/// A missing file or invalid text prompts reissue. A permissions error stops startup.
fn read(path: &Path) -> Result<Option<SessionToken>, Error> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error("read", path)(error)),
    };
    platform::check_secret(path, &file)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(io_error("read", path))?;
    Ok(String::from_utf8(bytes)
        .ok()
        .map(|text| SessionToken::new(text.trim())))
}

/// Reissues the credential of a stopped server using the same lock and
/// schema checks as the other offline maintenance commands.
pub(crate) fn rotate(
    root: Option<&Path>,
    env: crate::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let (held, store) = crate::data_dir::open_existing(root, env)?;
    if store.identity()?.is_none() {
        let _ = store.close();
        return Err(Error::Store(ritornel_engine::Error::Invalid(
            "no server identity yet; start the server once before rotating its credential",
        )));
    }
    let path = held.dir().credential();
    reissue_tracked(&store, &path)
        .map_err(|(published, error)| rotation_error(&path, published, error))?;
    store.close()?;
    writeln!(out, "Rotated the local credential.").map_err(Error::Output)
}

fn reissue(store: &ServerStore, path: &Path) -> Result<SessionToken, Error> {
    reissue_tracked(store, path).map_err(|(_, error)| match error {
        ritornel_engine::Error::Publish(source) => io_error("write", path)(source),
        other => Error::Store(other),
    })
}

fn reissue_tracked(
    store: &ServerStore,
    path: &Path,
) -> Result<SessionToken, (bool, ritornel_engine::Error)> {
    let target = path.to_owned();
    let published = Arc::new(AtomicBool::new(false));
    let mark = Arc::clone(&published);
    store
        .reissue_local_credential_with(move |token| write(&target, token, &mark))
        .map_err(|error| (published.load(Ordering::Acquire), error))
}

fn rotation_error(path: &Path, published: bool, error: ritornel_engine::Error) -> Error {
    match error {
        ritornel_engine::Error::Publish(source) => io_error("write", path)(source),
        other if published => Error::Credential(format!(
            "server.db: {other}; the credential file may have changed, so run `ritornel-server credential rotate` again"
        )),
        other => Error::Store(other),
    }
}

/// Writes the token, and says when the file has it, which it may though this fails.
fn write(path: &Path, token: &SessionToken, published: &AtomicBool) -> io::Result<()> {
    write_whole(path, token.expose(), &path.with_extension("tmp"), published)
}

/// The name that a provider's credential is written under before it is in place.
fn unfinished(path: &Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".tmp");
    name.into()
}

/// Keeps the credential of a provider in a file that the OS user alone can read, in place
/// of the one before.
pub(crate) fn write_secret(path: &Path, secret: &str) -> io::Result<()> {
    write_whole(path, secret, &unfinished(path), &AtomicBool::new(false))
}

/// Forgets the credential of a provider, if there is any, and one that a crash left half
/// written. That goes first, so that where this fails the one in place is as it was.
pub(crate) fn remove_secret(path: &Path) -> io::Result<()> {
    for path in [&unfinished(path), path] {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    if let Some(parent) = path.parent() {
        let _ = platform::sync_dir(parent);
    }
    Ok(())
}

/// Writes a secret under a temporary name, readable by the OS user alone
/// from the moment it exists, then renames it into place.
fn write_whole(
    path: &Path,
    secret: &str,
    temporary: &Path,
    published: &AtomicBool,
) -> io::Result<()> {
    match std::fs::remove_file(temporary) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(error);
        }
        _ => {}
    }
    let written = (|| {
        {
            let mut file = platform::create_private_file(temporary)?;
            writeln!(file, "{}", secret)?;
            file.sync_all()?;
        }
        std::fs::rename(temporary, path)?;
        published.store(true, Ordering::Release);
        if let Some(parent) = path.parent() {
            // Best effort: the file is already replaced, so a directory sync
            // failure must not roll back the database commit.
            let _ = platform::sync_dir(parent);
        }
        Ok(())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ritornel_engine::{OsEntropy, SystemClock};

    use super::*;
    use crate::platform::assert_private_mode;
    use crate::testing::Scratch;

    #[test]
    fn clearing_leaves_no_half_written_secret() {
        let scratch = Scratch::new();
        let path = scratch.path().join("discogs.token");
        write_secret(&path, "FIRST").unwrap();
        std::fs::write(unfinished(&path), "SECOND").unwrap();
        remove_secret(&path).unwrap();
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
        remove_secret(&path).unwrap();
    }

    #[test]
    fn credential_stays_where_its_half_written_one_cannot_be_removed() {
        let scratch = Scratch::new();
        let path = scratch.path().join("discogs.token");
        write_secret(&path, "FIRST").unwrap();
        // No file is removed by the name of a folder.
        std::fs::create_dir(unfinished(&path)).unwrap();
        remove_secret(&path).unwrap_err();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "FIRST\n");
    }

    fn store() -> ServerStore {
        ServerStore::open_in_memory(Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap()
    }

    fn token_in(path: &Path) -> SessionToken {
        read(path).unwrap().unwrap()
    }

    #[test]
    fn first_start_writes_the_token_where_only_the_os_user_can_read_it() {
        let scratch = Scratch::new();
        let path = scratch.path().join("credential");
        let store = store();
        let (_, issued) = store.ensure_identity("desk").unwrap();
        let issued = issued.unwrap();

        let (did, verifier) = ensure(&store, &path, Some(issued.clone())).unwrap();
        assert_eq!(did, Credential::Issued);
        assert!(verifier.accepts(&issued));
        assert_private_mode(&path);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{}\n", issued.expose())
        );
        assert!(store.is_local_credential(&token_in(&path)).unwrap());
        assert!(!scratch.path().join("credential.tmp").exists());
    }

    #[test]
    fn the_verifier_accepts_the_token_in_the_file_and_no_other() {
        let scratch = Scratch::new();
        let path = scratch.path().join("credential");
        let store = store();
        let (_, issued) = store.ensure_identity("desk").unwrap();
        let first = issued.clone().unwrap();
        ensure(&store, &path, issued).unwrap();

        // A later start keeps the token, and checks against the same one.
        let (did, kept) = ensure(&store, &path, None).unwrap();
        assert_eq!(did, Credential::Kept);
        assert!(kept.accepts(&first));
        assert!(kept.accepts(&token_in(&path)));
        for wrong in [
            "",
            "0",
            &first.expose()[1..],
            &format!("{}0", first.expose()),
        ] {
            assert!(!kept.accepts(&SessionToken::new(wrong)), "{}", wrong.len());
        }

        // A replaced token is the only one accepted from then on.
        std::fs::remove_file(&path).unwrap();
        let (did, replaced) = ensure(&store, &path, None).unwrap();
        assert_eq!(did, Credential::Replaced);
        assert!(replaced.accepts(&token_in(&path)));
        assert!(!replaced.accepts(&first));
        // What it holds is not printed.
        assert_eq!(format!("{replaced:?}"), "Verifier(<redacted>)");
    }

    #[test]
    fn a_lost_file_is_replaced_and_the_lost_token_stops_working() {
        let scratch = Scratch::new();
        let path = scratch.path().join("credential");
        let store = store();
        let (_, issued) = store.ensure_identity("desk").unwrap();
        let lost = issued.unwrap();
        // The file was never written, as after a crash between the commit
        // and the write, or a `server.db` restored from a backup.

        assert_eq!(ensure(&store, &path, None).unwrap().0, Credential::Replaced);
        assert_private_mode(&path);
        let replacement = token_in(&path);
        assert_ne!(replacement.expose(), lost.expose());
        assert!(store.is_local_credential(&replacement).unwrap());
        assert!(!store.is_local_credential(&lost).unwrap());
    }

    #[test]
    fn a_file_that_is_not_the_local_credential_is_replaced() {
        let scratch = Scratch::new();
        let path = scratch.path().join("credential");
        let store = store();
        let (_, issued) = store.ensure_identity("desk").unwrap();
        ensure(&store, &path, issued).unwrap();

        for wrong in [&b"a token from some other server\n"[..], b"", b"\xff\xfe"] {
            std::fs::write(&path, wrong).unwrap();
            assert_eq!(ensure(&store, &path, None).unwrap().0, Credential::Replaced);
            assert!(store.is_local_credential(&token_in(&path)).unwrap());
        }
    }

    #[test]
    fn a_failed_rotation_keeps_the_previous_file_and_session() {
        let scratch = Scratch::new();
        let path = scratch.path().join("credential");
        let store = store();
        let (_, issued) = store.ensure_identity("desk").unwrap();
        ensure(&store, &path, issued).unwrap();
        let old = token_in(&path);
        std::fs::create_dir(path.with_extension("tmp")).unwrap();
        assert!(reissue(&store, &path).is_err());
        assert_eq!(old.hash(), token_in(&path).hash());
        assert!(store.is_local_credential(&old).unwrap());
    }

    #[test]
    fn a_temporary_file_left_by_a_crash_is_no_obstacle_and_is_not_trusted() {
        let scratch = Scratch::new();
        let path = scratch.path().join("credential");
        let left_behind = scratch.path().join("credential.tmp");
        std::fs::write(&left_behind, "left by a crash, and open to everyone").unwrap();
        let store = store();
        let (_, issued) = store.ensure_identity("desk").unwrap();

        ensure(&store, &path, issued).unwrap();
        assert_private_mode(&path);
        assert!(store.is_local_credential(&token_in(&path)).unwrap());
        assert!(!left_behind.exists());
    }

    #[test]
    fn rotate_replaces_stopped_servers_credential_and_refuses_uninitialized_or_missing() {
        use crate::testing::env;

        let scratch = Scratch::new();
        let missing = scratch.path().join("missing");
        let mut out = Vec::new();
        assert!(rotate(Some(&missing), &env(&[]), &mut out).is_err());
        assert!(!missing.exists());

        // Existing directory with migrated server.db but no identity yet.
        let uninit = scratch.path().join("uninit");
        std::fs::create_dir_all(&uninit).unwrap();
        let db = uninit.join("server.db");
        let store = ServerStore::open(&db, Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        store.close().unwrap();
        let err = rotate(Some(&uninit), &env(&[]), &mut out).unwrap_err();
        assert_eq!(
            err.to_string(),
            "server.db: no server identity yet; start the server once before rotating its credential"
        );
        assert!(!uninit.join("credential").exists());

        // Initialized server: rotate revokes old token, writes a new private one, and closes WAL.
        let data = scratch.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let db = data.join("server.db");
        let cred = data.join("credential");
        let store = ServerStore::open(&db, Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        let (_, issued) = store.ensure_identity("desk").unwrap();
        let old = issued.clone().unwrap();
        ensure(&store, &cred, issued).unwrap();
        store.close().unwrap();

        // While the directory lock is held, rotate fails with Error::InUse.
        let held = crate::HeldDir::take(data.clone()).unwrap();
        assert!(matches!(
            rotate(Some(&data), &env(&[]), &mut out),
            Err(Error::InUse { .. })
        ));
        drop(held);

        out.clear();
        rotate(Some(&data), &env(&[]), &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Rotated the local credential.\n"
        );
        assert_private_mode(&cred);
        assert!(!data.join("server.db-wal").exists());

        let rotated = token_in(&cred);
        assert_ne!(rotated.expose(), old.expose());
        let store = ServerStore::open(&db, Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        assert!(store.is_local_credential(&rotated).unwrap());
        assert!(!store.is_local_credential(&old).unwrap());
        store.close().unwrap();
    }

    #[test]
    fn commit_failure_after_rename_warns_to_rotate_again_and_next_start_heals() {
        use crate::testing::env;

        let scratch = Scratch::new();
        let data = scratch.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let db = data.join("server.db");
        let cred = data.join("credential");
        let store = ServerStore::open(&db, Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        let (_, issued) = store.ensure_identity("desk").unwrap();
        let old = issued.clone().unwrap();
        ensure(&store, &cred, issued).unwrap();
        store.close().unwrap();

        // Force COMMIT to fail via a deferred foreign-key violation triggered
        // by inserting the new session, after `credential::write` has already
        // renamed the new file into place.
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE test_parent (id INTEGER PRIMARY KEY) STRICT;
                 CREATE TABLE test_child (
                     parent_id INTEGER NOT NULL REFERENCES test_parent(id)
                         DEFERRABLE INITIALLY DEFERRED
                 ) STRICT;
                 CREATE TRIGGER fail_session_commit AFTER INSERT ON session BEGIN
                     INSERT INTO test_child (parent_id) VALUES (999);
                 END;",
            )
            .unwrap();
        }

        let mut out = Vec::new();
        let err = rotate(Some(&data), &env(&[]), &mut out)
            .unwrap_err()
            .to_string();
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(
            err.contains("the credential file may have changed, so run `ritornel-server credential rotate` again"),
            "{err}"
        );
        let orphaned = token_in(&cred);
        assert_ne!(orphaned.expose(), old.expose());

        // Clear the injected failure and simulate the next server start.
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "DROP TRIGGER fail_session_commit;
                 DROP TABLE test_child;
                 DROP TABLE test_parent;",
            )
            .unwrap();
        }

        let store = ServerStore::open(&db, Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        assert!(store.is_local_credential(&old).unwrap());
        assert!(!store.is_local_credential(&orphaned).unwrap());

        let (did, verifier) = ensure(&store, &cred, None).unwrap();
        assert_eq!(did, Credential::Replaced);
        let healed = token_in(&cred);
        assert_ne!(healed.expose(), old.expose());
        assert_ne!(healed.expose(), orphaned.expose());
        assert!(verifier.accepts(&healed));
        assert!(store.is_local_credential(&healed).unwrap());
        assert!(!store.is_local_credential(&old).unwrap());
        assert!(!store.is_local_credential(&orphaned).unwrap());
        store.close().unwrap();
    }
}
