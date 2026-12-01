//! `server.db`: what describes this machine. In this layer that is the
//! server's identity and the local credential's session. See "Storage split"
//! in docs/internals/server.md and "Server identity and hub role" in
//! docs/internals/linking.md.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ValueRef};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};

use crate::migrate::{self, Migrated};
use crate::secret::SigningKey;
use crate::sqlite::{self, Location, Reader, Writer};
use crate::{Clock, Entropy, Error, Id, SessionToken, new_id};

/// The `server_setting` row that says which session is the local
/// credential's. Its value is that session's row ID.
const LOCAL_CREDENTIAL_SESSION: &str = "local_credential_session_id";

/// The `server_setting` row that says whether the hub watches its folders.
/// Absent means it does.
const WATCH_SETTING: &str = "library.watch";

/// The `server_setting` row that says when this server keeps its machine
/// from sleeping for its linked servers. Absent means the default.
const AWAKE_SETTING: &str = "link.awake";

/// The `server_setting` rows that say when this server last backed up, and
/// when a backup last failed if none has worked since.
const BACKUP_TAKEN: &str = "backup.last";
const BACKUP_FAILED: &str = "backup.failed";

/// A setting of this machine that a command changes, for
/// [`ServerStore::change_once`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingChange {
    /// Watching the library's folders, on or off.
    Watching(bool),
    /// When to keep the machine awake for linked servers.
    Awake(ritornel_contract::Awake),
    /// Scrobbling to a service, on from now or off.
    Scrobbling {
        /// The service.
        service: String,
        /// On or off.
        on: bool,
        /// Where this server runs, which scrobbling turned on is bound to.
        /// `None` where that cannot be told, and it is not turned on.
        place: Option<crate::ScrobblingPlace>,
    },
    /// Signing out of a service.
    SignOut {
        /// The service.
        service: String,
    },
}

/// What [`ServerStore::change_once`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Changed {
    /// Whether the change was made now: `false` for a command carried out
    /// before, which changed nothing this time.
    pub now: bool,
    /// What the change found the first time: for a sign-out, whether there
    /// was a session; for the others, `true`.
    pub found: bool,
}

fn set_watching(connection: &Connection, on: bool) -> Result<(), Error> {
    connection.execute(
        "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
        (WATCH_SETTING, if on { "true" } else { "false" }),
    )?;
    Ok(())
}

fn set_awake(connection: &Connection, awake: ritornel_contract::Awake) -> Result<(), Error> {
    let value = serde_json::to_string(&awake)
        .map_err(|_| Error::Invalid("the wake setting could not be written"))?;
    connection.execute(
        "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
        (AWAKE_SETTING, value),
    )?;
    Ok(())
}

/// A backup that was written: when, where and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BackupTaken {
    /// When it was taken.
    pub at_ms: i64,
    /// The folder it was written to.
    pub path: String,
    /// `on_demand` or `before_migration`.
    pub reason: String,
}

/// A backup that could not be written.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BackupFailed {
    /// When it failed.
    pub at_ms: i64,
    /// What went wrong, as a person reads it.
    pub message: String,
}

/// The label of the local credential's session. Display text only.
const LOCAL_CREDENTIAL_LABEL: &str = "local owner";

/// A server's own record of its role. The library's hub pointer decides
/// which server is the hub ("Server identity and hub role" in
/// docs/internals/linking.md), and until there is a library every server
/// is unassigned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// It has no library and is linked to none.
    Unassigned,
    /// It holds the library.
    Hub,
    /// It is linked to a hub.
    Satellite,
}

impl FromSql for Role {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_str()? {
            "unassigned" => Ok(Self::Unassigned),
            "hub" => Ok(Self::Hub),
            "satellite" => Ok(Self::Satellite),
            _ => Err(FromSqlError::InvalidType),
        }
    }
}

/// The public half of a server's identity. The signing key stays in the
/// database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerIdentity {
    /// The server's ID: a UUIDv7 made on first start and never changed.
    pub server_id: Id,
    /// The Ed25519 public key that clients and peers pin.
    pub public_key: [u8; 32],
    /// The server's display name.
    pub name: String,
    /// The server's own record of its role.
    pub role: Role,
    /// The library it holds, as a hub, or is linked to, as a satellite.
    pub library_id: Option<Id>,
    /// When the identity was created, as Unix milliseconds.
    pub created_at_ms: i64,
}

/// An open `server.db`: one write connection on a thread of its own, and a
/// read-only connection for reads.
#[derive(Debug)]
pub struct ServerStore {
    writer: Writer,
    reader: Reader,
    clock: Arc<dyn Clock>,
    entropy: Arc<dyn Entropy>,
    migrated: Migrated,
    /// Active jobs asked to stop during this run, updated after
    /// `cancel_job` commits and before it returns so a library write
    /// beginning its transaction sees the cancel at once without a second
    /// database read.
    pub(crate) cancels: Arc<Mutex<HashSet<i64>>>,
    /// The first queue entry row no player has been given.
    pub(crate) next_entry_row: Mutex<i64>,
}

impl ServerStore {
    /// Opens the database at `path`, creating it if it is missing, and
    /// brings its schema up to date.
    ///
    /// It refuses, and changes nothing, if the SQLite built in is not
    /// [`SQLITE_VERSION`](crate::SQLITE_VERSION), if the file was written by
    /// a newer version of this program, or if a migration it was built with
    /// has since changed.
    pub fn open(
        path: &Path,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
    ) -> Result<Self, Error> {
        Self::open_at(Location::File(path.to_owned()), clock, entropy)
    }

    /// Opens an existing `server.db` at `path` only if it is already at the
    /// current schema version. Never creates a missing file or applies
    /// migrations (so local maintenance commands never migrate without the
    /// server's pre-migration backup).
    pub fn open_existing(
        path: &Path,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
    ) -> Result<Self, Error> {
        let meta = std::fs::metadata(path).map_err(Error::Io)?;
        if !meta.is_file() || meta.len() == 0 {
            return Err(Error::Invalid("server.db is missing or empty"));
        }
        sqlite::assert_version()?;
        let location = Location::File(path.to_owned());
        let ro = location.open(rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let migrated = migrate::verify(&ro, migrate::SERVER)?;
        drop(ro);
        let writer = Writer::start(&location, "server.db writer", migrate::SERVER)?;
        let reader = Reader::open(&location)?;
        Ok(Self {
            writer,
            reader,
            clock,
            entropy,
            migrated,
            cancels: Arc::default(),
            next_entry_row: Mutex::new(1),
        })
    }

    /// Opens a new, empty database in memory, for tests.
    pub fn open_in_memory(clock: Arc<dyn Clock>, entropy: Arc<dyn Entropy>) -> Result<Self, Error> {
        Self::open_at(Location::memory(), clock, entropy)
    }

    fn open_at(
        location: Location,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
    ) -> Result<Self, Error> {
        sqlite::assert_version()?;
        let writer = Writer::start(&location, "server.db writer", migrate::SERVER)?;
        let migrated = {
            let clock = Arc::clone(&clock);
            writer.call(move |connection| migrate::run(connection, migrate::SERVER, &*clock))?
        };
        let reader = Reader::open(&location)?;
        Ok(Self {
            writer,
            reader,
            clock,
            entropy,
            migrated,
            cancels: Arc::default(),
            next_entry_row: Mutex::new(1),
        })
    }

    /// The schema version the database is at.
    pub fn schema_version(&self) -> i64 {
        self.migrated.version
    }

    /// How many migrations opening the database applied. 0 when it was up
    /// to date.
    pub fn migrations_applied(&self) -> usize {
        self.migrated.applied
    }

    /// The server's identity, if it has one yet.
    pub fn identity(&self) -> Result<Option<ServerIdentity>, Error> {
        self.reader.call(read_identity)
    }

    /// Gives the server its identity if it has none: a new ID, a new signing
    /// key and the local credential's session, all in one transaction, so a
    /// server never runs with half an identity.
    ///
    /// The token is returned only by the call that created it. The database
    /// keeps its hash, so the caller must put the token where the local
    /// owner can read it, or [reissue](Self::reissue_local_credential_with) it.
    /// `name` is used only when the identity is created.
    pub fn ensure_identity(
        &self,
        name: &str,
    ) -> Result<(ServerIdentity, Option<SessionToken>), Error> {
        let (clock, entropy) = (Arc::clone(&self.clock), Arc::clone(&self.entropy));
        let name = name.to_owned();
        self.writer.call(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(identity) = read_identity(&transaction)? {
                return Ok((identity, None));
            }
            let now_ms = clock.now_ms();
            let key = SigningKey::generate(&*entropy)?;
            let identity = ServerIdentity {
                server_id: new_id(now_ms, &*entropy)?,
                public_key: key.public_key(),
                name,
                // What the two columns default to.
                role: Role::Unassigned,
                library_id: None,
                created_at_ms: now_ms,
            };
            transaction.execute(
                "INSERT INTO server_identity
                   (id, server_id, signing_key, public_key, name, created_at_ms)
                 VALUES (1, ?1, ?2, ?3, ?4, ?5)",
                (
                    identity.server_id.as_bytes(),
                    key.expose(),
                    identity.public_key,
                    &identity.name,
                    identity.created_at_ms,
                ),
            )?;
            let token = issue_local_credential(&transaction, now_ms, &*entropy)?;
            transaction.commit()?;
            Ok((identity, Some(token)))
        })
    }

    /// What this server signs with. `None` before it has an identity.
    pub fn signer(&self) -> Result<Option<crate::Signer>, Error> {
        self.reader.call(|connection| {
            Ok(connection
                .query_row(
                    "SELECT signing_key FROM server_identity WHERE id = 1",
                    [],
                    |row| row.get::<_, [u8; 32]>(0),
                )
                .optional()?
                .map(crate::Signer::from_seed))
        })
    }

    /// Changes the server's display name, and returns the identity as it
    /// now is: `None` if the server has none yet. The ID and the key never
    /// change. What a name may be is for whoever passes it to decide: the
    /// server's `name` setting is checked as it is read.
    pub fn rename(&self, name: &str) -> Result<Option<ServerIdentity>, Error> {
        let name = name.to_owned();
        self.writer.call(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            transaction.execute("UPDATE server_identity SET name = ?1 WHERE id = 1", [&name])?;
            let identity = read_identity(&transaction)?;
            transaction.commit()?;
            Ok(identity)
        })
    }

    /// Records that this server is the hub of the library `library_id`,
    /// and returns the identity as it now is: `None` if the server has none
    /// yet. This is the server's own claim. The library's hub pointer is
    /// what decides, and it is written first, in `library.db`.
    ///
    /// Refuses if the server is already a satellite, holds a hub link, or
    /// already claims a different library. Re-claiming the same library as
    /// hub is idempotent.
    pub fn claim_library(&self, library_id: Id) -> Result<Option<ServerIdentity>, Error> {
        self.writer.call(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let Some(identity) = read_identity(&transaction)? else {
                return Ok(None);
            };
            if identity.role == Role::Hub && identity.library_id == Some(library_id) {
                return Ok(Some(identity));
            }
            let has_hub_link: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM hub_link WHERE id = 1)",
                [],
                |row| row.get(0),
            )?;
            if identity.role != Role::Unassigned || has_hub_link {
                return Err(Error::Invalid(
                    "this server already holds a library or is linked to a hub",
                ));
            }
            transaction.execute(
                "UPDATE server_identity SET role = 'hub', library_id = ?1 WHERE id = 1",
                [library_id.as_bytes()],
            )?;
            let identity = read_identity(&transaction)?;
            transaction.commit()?;
            Ok(identity)
        })
    }

    /// Whether the hub watches its folders for changes: on unless turned
    /// off. See "Watching" in docs/internals/identity.md.
    pub fn watching(&self) -> Result<bool, Error> {
        self.reader.call(|connection| {
            let value: Option<String> = connection
                .query_row(
                    "SELECT value_json FROM server_setting WHERE key = ?1",
                    [WATCH_SETTING],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(value.as_deref() != Some("false"))
        })
    }

    /// When this server keeps its machine from sleeping for its linked
    /// servers, if it has been set. A stored value that cannot be read is
    /// [`Error::Invalid`]. See "Keeping a hub awake" in
    /// docs/internals/server.md.
    pub fn awake(&self) -> Result<Option<ritornel_contract::Awake>, Error> {
        self.reader.call(|connection| {
            let value: Option<String> = connection
                .query_row(
                    "SELECT value_json FROM server_setting WHERE key = ?1",
                    [AWAKE_SETTING],
                    |row| row.get(0),
                )
                .optional()?;
            value
                .map(|value| serde_json::from_str(&value))
                .transpose()
                .map_err(|_| Error::Invalid("the stored wake setting cannot be read"))
        })
    }

    /// Turns watching on or off, for this machine.
    pub fn set_watching(&self, on: bool) -> Result<(), Error> {
        self.writer
            .call(move |connection| set_watching(connection, on))
    }

    /// Carries out a command that changes a setting of this machine, once:
    /// the change and its receipt are written together. The same command
    /// again changes nothing, so a retry that arrives after a newer command
    /// never undoes it; the same ID with other params is refused. Scrobbling
    /// with no session to turn it on or off for is refused as
    /// [`Error::NotFound`], and turned on with no place to bind it to as
    /// [`Error::NoMachineId`], and nothing is kept of the command.
    pub fn change_once(
        &self,
        command: crate::Command,
        method: &'static str,
        change: SettingChange,
    ) -> Result<Changed, Error> {
        self.transact(move |transaction, now_ms, _| {
            if let Some(stored) = crate::jobs::receipt(transaction, &command)? {
                return Ok(Changed {
                    now: false,
                    found: stored == "true",
                });
            }
            let found = match &change {
                SettingChange::Watching(on) => set_watching(transaction, *on).map(|()| true)?,
                SettingChange::Awake(awake) => set_awake(transaction, *awake).map(|()| true)?,
                SettingChange::Scrobbling { service, on, place } => {
                    if !crate::service_session::set_scrobbling(
                        transaction,
                        service,
                        place.as_ref().filter(|_| *on),
                        now_ms,
                    )? {
                        return Err(Error::NotFound("no session at the service"));
                    }
                    if *on && place.is_none() {
                        return Err(Error::NoMachineId);
                    }
                    true
                }
                SettingChange::SignOut { service } => {
                    crate::service_session::remove_session(transaction, service)?
                }
            };
            crate::jobs::record_receipt(
                transaction,
                &command,
                method,
                if found { "true" } else { "false" },
                now_ms,
            )?;
            Ok(Changed { now: true, found })
        })
    }

    /// The last backup this server wrote, and the last that failed if
    /// none has been written since.
    pub fn backups(&self) -> Result<(Option<BackupTaken>, Option<BackupFailed>), Error> {
        self.reader.call(|connection| {
            let read = |key: &str| -> Result<Option<String>, Error> {
                Ok(connection
                    .query_row(
                        "SELECT value_json FROM server_setting WHERE key = ?1",
                        [key],
                        |row| row.get(0),
                    )
                    .optional()?)
            };
            let taken = read(BACKUP_TAKEN)?
                .map(|json| serde_json::from_str(&json))
                .transpose()?;
            let failed = read(BACKUP_FAILED)?
                .map(|json| serde_json::from_str(&json))
                .transpose()?;
            Ok((taken, failed))
        })
    }

    /// Records a backup that was written. A failure before it is over.
    pub fn backup_taken(&self, taken: &BackupTaken) -> Result<(), Error> {
        let json = serde_json::to_string(taken)?;
        self.writer.call(move |connection| {
            let transaction = connection.transaction()?;
            transaction.execute(
                "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
                (BACKUP_TAKEN, &json),
            )?;
            transaction.execute("DELETE FROM server_setting WHERE key = ?1", [BACKUP_FAILED])?;
            transaction.commit()?;
            Ok(())
        })
    }

    /// Records a backup that could not be written. The last one that was
    /// is kept.
    pub fn backup_failed(&self, failed: &BackupFailed) -> Result<(), Error> {
        let json = serde_json::to_string(failed)?;
        self.writer.call(move |connection| {
            connection.execute(
                "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
                (BACKUP_FAILED, &json),
            )?;
            Ok(())
        })
    }

    /// The public ID of the local credential's session: the actor on every
    /// command that session sends. `None` before the server has an
    /// identity.
    pub fn local_session(&self) -> Result<Option<Id>, Error> {
        self.reader.call(|connection| {
            Ok(connection
                .query_row(
                    "SELECT session.public_id
                     FROM session
                     JOIN server_setting
                       ON server_setting.key = ?1
                      AND session.id = CAST(server_setting.value_json AS INTEGER)
                     WHERE session.revoked_at_ms IS NULL",
                    [LOCAL_CREDENTIAL_SESSION],
                    |row| row.get(0),
                )
                .optional()?
                .map(Id::from_bytes))
        })
    }

    /// Whether `token` is the local credential: the token of the local
    /// credential's session, which has not been revoked.
    pub fn is_local_credential(&self, token: &SessionToken) -> Result<bool, Error> {
        let hash = token.hash();
        self.reader.call(|connection| {
            Ok(connection.query_row(
                "SELECT EXISTS (
                   SELECT 1
                   FROM session
                   JOIN server_setting
                     ON server_setting.key = ?1
                    AND session.id = CAST(server_setting.value_json AS INTEGER)
                   WHERE session.token_hash = ?2 AND session.revoked_at_ms IS NULL
                 )",
                (LOCAL_CREDENTIAL_SESSION, hash),
                |row| row.get(0),
            )?)
        })
    }

    /// Revokes the local credential's session and issues a new one, in one
    /// transaction. This is what puts things right when the token has been
    /// lost: only its hash is kept, so it cannot be read back.
    #[cfg(test)]
    pub fn reissue_local_credential(&self) -> Result<SessionToken, Error> {
        self.reissue_local_credential_with(|_| Ok(()))
    }

    /// Publishes the replacement before committing its hash and revoking the
    /// old session. A failure before `publish` replaces the file rolls the
    /// transaction back and changes nothing; if committing fails after the
    /// file was replaced, the next start sees a mismatch and issues another
    /// credential.
    pub fn reissue_local_credential_with(
        &self,
        publish: impl FnOnce(&SessionToken) -> std::io::Result<()> + Send + 'static,
    ) -> Result<SessionToken, Error> {
        let (clock, entropy) = (Arc::clone(&self.clock), Arc::clone(&self.entropy));
        self.writer.call(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now_ms = clock.now_ms();
            transaction.execute(
                "UPDATE session SET revoked_at_ms = ?1
                 WHERE revoked_at_ms IS NULL
                   AND id = (SELECT CAST(value_json AS INTEGER) FROM server_setting WHERE key = ?2)",
                (now_ms, LOCAL_CREDENTIAL_SESSION),
            )?;
            let token = issue_local_credential(&transaction, now_ms, &*entropy)?;
            publish(&token).map_err(Error::Publish)?;
            transaction.commit()?;
            Ok(token)
        })
    }

    /// Runs `work` in one write transaction, with the time it began.
    pub(crate) fn transact<T, F>(&self, work: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>, i64, &dyn Entropy) -> Result<T, Error> + Send + 'static,
    {
        let (clock, entropy) = (Arc::clone(&self.clock), Arc::clone(&self.entropy));
        self.writer.call(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let done = work(&transaction, clock.now_ms(), &*entropy)?;
            transaction.commit()?;
            Ok(done)
        })
    }

    /// A new ID, for what this server makes.
    pub fn fresh_id(&self) -> Result<Id, Error> {
        self.new_id()
    }

    pub(crate) fn new_id(&self) -> Result<Id, Error> {
        new_id(self.clock.now_ms(), &*self.entropy)
    }

    /// Runs a short read on the read-only connection.
    pub(crate) fn read<T>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.reader.call(work)
    }

    /// Closes the database after a clean stop: moves the write-ahead log
    /// into the file and empties it.
    pub fn close(self) -> Result<(), Error> {
        drop(self.reader);
        self.writer.close()
    }
}

pub(crate) fn read_identity(connection: &Connection) -> Result<Option<ServerIdentity>, Error> {
    Ok(connection
        .query_row(
            "SELECT server_id, public_key, name, role, library_id, created_at_ms
             FROM server_identity WHERE id = 1",
            [],
            |row| {
                Ok(ServerIdentity {
                    server_id: Id::from_bytes(row.get(0)?),
                    public_key: row.get(1)?,
                    name: row.get(2)?,
                    role: row.get(3)?,
                    library_id: row.get::<_, Option<[u8; 16]>>(4)?.map(Id::from_bytes),
                    created_at_ms: row.get(5)?,
                })
            },
        )
        .optional()?)
}

/// Encodes a permission set as a canonical JSON array of wire names.
pub(crate) fn permissions_to_json(permissions: ritornel_contract::PermissionSet) -> String {
    serde_json::to_string(&permissions.to_vec()).unwrap_or_else(|_| "[]".to_owned())
}

/// Decodes a stored JSON array of permission names into a [`ritornel_contract::PermissionSet`].
pub(crate) fn permissions_from_json(raw: &str) -> Result<ritornel_contract::PermissionSet, Error> {
    let parsed: Vec<ritornel_contract::Permission> = serde_json::from_str(raw)?;
    Ok(ritornel_contract::PermissionSet::from_slice(&parsed))
}

/// Adds an `owner` session for the person at this machine and points the
/// local-credential setting at it. Only the token's hash is stored.
fn issue_local_credential(
    transaction: &Transaction<'_>,
    now_ms: i64,
    entropy: &dyn Entropy,
) -> Result<SessionToken, Error> {
    let token = SessionToken::generate(entropy)?;
    let perms = permissions_to_json(ritornel_contract::PermissionSet::ALL);
    transaction.execute(
        "INSERT INTO session
           (public_id, subject_kind, label, kind, role, permissions_json, token_hash, created_at_ms)
         VALUES (?1, 'person', ?2, 'full', 'owner', ?3, ?4, ?5)",
        (
            new_id(now_ms, entropy)?.as_bytes(),
            LOCAL_CREDENTIAL_LABEL,
            &perms,
            token.hash(),
            now_ms,
        ),
    )?;
    transaction.execute(
        "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
        (
            LOCAL_CREDENTIAL_SESSION,
            transaction.last_insert_rowid().to_string(),
        ),
    )?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, Verifier, VerifyingKey};

    use super::*;
    use crate::testing::{CountingEntropy, FixedClock, Scratch};
    use crate::{OsEntropy, SystemClock};

    const T0: i64 = 1_763_000_000_000;

    fn in_memory(clock: &Arc<FixedClock>) -> ServerStore {
        ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default())).unwrap()
    }

    fn on_disk(path: &Path) -> Result<ServerStore, Error> {
        ServerStore::open(path, Arc::new(SystemClock), Arc::new(OsEntropy))
    }

    /// One row of `session`, as the tests look at it.
    #[derive(Debug, PartialEq, Eq)]
    struct Session {
        subject_kind: String,
        label: String,
        kind: String,
        token_hash: Vec<u8>,
        has_listener: bool,
        has_media_token: bool,
        created_at_ms: i64,
        revoked_at_ms: Option<i64>,
    }

    fn sessions(store: &ServerStore) -> Vec<Session> {
        store
            .reader
            .call(|connection| {
                let mut statement = connection.prepare(
                    "SELECT subject_kind, label, kind, token_hash, listener_pid IS NOT NULL,
                            media_token_hash IS NOT NULL, created_at_ms, revoked_at_ms
                     FROM session ORDER BY id",
                )?;
                let rows = statement.query_map([], |row| {
                    Ok(Session {
                        subject_kind: row.get(0)?,
                        label: row.get(1)?,
                        kind: row.get(2)?,
                        token_hash: row.get(3)?,
                        has_listener: row.get(4)?,
                        has_media_token: row.get(5)?,
                        created_at_ms: row.get(6)?,
                        revoked_at_ms: row.get(7)?,
                    })
                })?;
                Ok(rows.collect::<Result<_, _>>()?)
            })
            .unwrap()
    }

    #[test]
    fn the_wake_setting_is_the_default_until_set_and_kept_once_set() {
        let clock = Arc::new(FixedClock::at(T0));
        let store = in_memory(&clock);
        assert_eq!(store.awake().unwrap(), None);
        let command = crate::Command {
            id: Id::from_bytes([7; 16]),
            fingerprint: crate::Fingerprint::of("server.setSettings", b"never"),
        };
        let changed = store
            .change_once(
                command,
                "server.setSettings",
                SettingChange::Awake(ritornel_contract::Awake::Never),
            )
            .unwrap();
        assert!(changed.now);
        assert_eq!(
            store.awake().unwrap(),
            Some(ritornel_contract::Awake::Never)
        );
        // The same command again changes nothing.
        let again = store
            .change_once(
                command,
                "server.setSettings",
                SettingChange::Awake(ritornel_contract::Awake::Always),
            )
            .unwrap();
        assert!(!again.now);
        assert_eq!(
            store.awake().unwrap(),
            Some(ritornel_contract::Awake::Never)
        );
    }

    #[test]
    fn a_store_can_be_shared_between_threads() {
        fn shared<T: Send + Sync>() {}
        shared::<ServerStore>();
    }

    #[test]
    fn a_new_database_is_at_the_newest_schema_and_has_no_identity() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        assert_eq!(store.schema_version(), crate::SERVER_SCHEMA_VERSION);
        assert_eq!(store.migrations_applied(), migrate::SERVER.len());
        assert_eq!(store.identity().unwrap(), None);
        assert!(sessions(&store).is_empty());
    }

    #[test]
    fn first_start_creates_the_id_the_key_and_the_local_session_together() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let (identity, token) = store.ensure_identity("desk").unwrap();
        let token = token.unwrap();

        // T0 is 0x019a_7afd_1e00 milliseconds. The counting source gives the
        // key bytes 00 to 1f, then the ID bytes 20 to 29.
        assert_eq!(
            identity.server_id.to_string(),
            "019a7afd-1e00-7021-a223-242526272829"
        );
        assert_eq!(identity.name, "desk");
        assert_eq!(identity.role, Role::Unassigned);
        assert_eq!(identity.library_id, None);
        assert_eq!(identity.created_at_ms, T0);
        assert_eq!(store.identity().unwrap(), Some(identity));

        assert_eq!(
            sessions(&store),
            [Session {
                subject_kind: "person".to_owned(),
                label: "local owner".to_owned(),
                kind: "full".to_owned(),
                token_hash: token.hash().to_vec(),
                has_listener: false,
                has_media_token: false,
                created_at_ms: T0,
                revoked_at_ms: None,
            }]
        );
        assert!(store.is_local_credential(&token).unwrap());
    }

    #[test]
    fn the_stored_key_pair_signs_and_verifies() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let (identity, _) = store.ensure_identity("desk").unwrap();
        let (signing_key, role, library): ([u8; 32], String, Option<Vec<u8>>) = store
            .reader
            .call(|connection| {
                Ok(connection.query_row(
                    "SELECT signing_key, role, library_id FROM server_identity",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?)
            })
            .unwrap();
        let signature = ed25519_dalek::SigningKey::from_bytes(&signing_key).sign(b"nonce");
        VerifyingKey::from_bytes(&identity.public_key)
            .unwrap()
            .verify(b"nonce", &signature)
            .unwrap();
        // A new server claims no library.
        assert_eq!((role.as_str(), library), ("unassigned", None));
    }

    #[test]
    fn the_token_itself_is_nowhere_in_the_database() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let (_, token) = store.ensure_identity("desk").unwrap();
        let token = token.unwrap();
        let [session] = sessions(&store).try_into().unwrap();
        assert_eq!(session.token_hash.len(), 32);
        assert_ne!(session.token_hash, token.expose().as_bytes());

        let holding_it: i64 = store
            .reader
            .call(|connection| {
                Ok(connection.query_row(
                    "SELECT (SELECT count(*) FROM session
                             WHERE instr(hex(token_hash), upper(?1)) OR label = ?1)
                          + (SELECT count(*) FROM server_setting WHERE instr(value_json, ?1))
                          + (SELECT count(*) FROM server_identity WHERE name = ?1)",
                    [token.expose()],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(holding_it, 0);
    }

    #[test]
    fn a_second_call_changes_nothing_and_gives_no_token() {
        let clock = Arc::new(FixedClock::at(T0));
        let store = in_memory(&clock);
        let (first, token) = store.ensure_identity("desk").unwrap();
        let before = sessions(&store);

        clock.set(T0 + 60_000);
        let (second, none) = store.ensure_identity("another name").unwrap();
        assert_eq!(second, first);
        assert!(none.is_none());
        assert_eq!(sessions(&store), before);
        assert!(store.is_local_credential(&token.unwrap()).unwrap());
    }

    #[test]
    fn renaming_changes_the_name_and_nothing_else() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        assert_eq!(store.rename("too early").unwrap(), None);

        let (first, token) = store.ensure_identity("desk").unwrap();
        let renamed = store.rename("attic").unwrap().unwrap();
        assert_eq!(
            renamed,
            ServerIdentity {
                name: "attic".to_owned(),
                ..first
            }
        );
        assert_eq!(store.identity().unwrap(), Some(renamed));
        assert!(store.is_local_credential(&token.unwrap()).unwrap());
    }

    #[test]
    fn the_role_is_read_as_the_database_holds_it() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        store.ensure_identity("desk").unwrap();
        for (stored, role) in [("hub", Role::Hub), ("satellite", Role::Satellite)] {
            store
                .writer
                .call(move |connection| {
                    Ok(connection.execute("UPDATE server_identity SET role = ?1", [stored])?)
                })
                .unwrap();
            assert_eq!(store.identity().unwrap().unwrap().role, role);
        }
    }

    #[test]
    fn claiming_a_library_makes_the_server_its_hub_and_changes_nothing_else() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let library = Id::from_bytes([0x1b; 16]);
        assert_eq!(store.claim_library(library).unwrap(), None);

        let (first, token) = store.ensure_identity("desk").unwrap();
        let claimed = store.claim_library(library).unwrap().unwrap();
        assert_eq!(
            claimed,
            ServerIdentity {
                role: Role::Hub,
                library_id: Some(library),
                ..first
            }
        );
        assert_eq!(store.identity().unwrap(), Some(claimed.clone()));
        assert!(store.is_local_credential(&token.unwrap()).unwrap());
        // Claiming it again is the same claim.
        assert_eq!(store.claim_library(library).unwrap(), Some(claimed));

        // Claiming a different library on an existing hub is refused.
        let other = Id::from_bytes([0x2c; 16]);
        assert!(matches!(store.claim_library(other), Err(Error::Invalid(_))));
    }

    #[test]
    fn claiming_a_library_is_refused_on_a_linked_satellite() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        store.ensure_identity("kitchen").unwrap();
        let hub = Id::from_bytes([0x31; 16]);
        let library = Id::from_bytes([0x32; 16]);
        store
            .link_to_hub(
                &crate::HubLink {
                    hub,
                    hub_public_key: [0x44; 32],
                    hub_name: "desk".to_owned(),
                    library_id: library,
                    hub_epoch: 1,
                    routes: vec!["127.0.0.1:4747".to_owned()],
                    token: SessionToken::new("a".repeat(64)),
                    linked_at_ms: T0,
                },
                crate::Command {
                    id: Id::from_bytes([0x55; 16]),
                    fingerprint: crate::Fingerprint::of("link.join", &[]),
                },
            )
            .unwrap();
        assert_eq!(store.identity().unwrap().unwrap().role, Role::Satellite);
        assert!(matches!(
            store.claim_library(Id::from_bytes([0x33; 16])),
            Err(Error::Invalid(_))
        ));
        assert_eq!(store.identity().unwrap().unwrap().role, Role::Satellite);
    }

    #[test]
    fn the_local_session_is_the_one_the_credential_holds_now() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        assert_eq!(store.local_session().unwrap(), None);
        store.ensure_identity("desk").unwrap();
        // The counting source gives the key 00 to 1f, the server's ID 20
        // to 29, the token 2a to 49 and the session's ID 4a to 53.
        let first = store.local_session().unwrap().unwrap();
        assert_eq!(first.to_string(), "019a7afd-1e00-7a4b-8c4d-4e4f50515253");

        store.reissue_local_credential().unwrap();
        let second = store.local_session().unwrap().unwrap();
        assert_ne!(second, first);
    }

    #[test]
    fn a_token_the_server_did_not_issue_is_not_the_local_credential() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        assert!(
            !store
                .is_local_credential(&SessionToken::new("made up"))
                .unwrap()
        );
        store.ensure_identity("desk").unwrap();
        assert!(
            !store
                .is_local_credential(&SessionToken::new("made up"))
                .unwrap()
        );
        assert!(!store.is_local_credential(&SessionToken::new("")).unwrap());
    }

    #[test]
    fn reissuing_revokes_the_old_session_and_the_new_token_works() {
        let clock = Arc::new(FixedClock::at(T0));
        let store = in_memory(&clock);
        let (identity, old) = store.ensure_identity("desk").unwrap();
        let old = old.unwrap();

        clock.set(T0 + 5_000);
        let new = store.reissue_local_credential().unwrap();
        assert_ne!(new.expose(), old.expose());
        assert!(store.is_local_credential(&new).unwrap());
        assert!(!store.is_local_credential(&old).unwrap());

        let all = sessions(&store);
        let revoked: Vec<_> = all.iter().map(|session| session.revoked_at_ms).collect();
        assert_eq!(revoked, [Some(T0 + 5_000), None]);
        assert_eq!(all.last().unwrap().token_hash, new.hash());
        // The identity is not part of it.
        assert_eq!(store.identity().unwrap(), Some(identity));
    }

    #[test]
    fn adding_the_cache_to_schema_two_preserves_settings_and_roots() {
        let scratch = Scratch::new();
        let path = scratch.path().join("server.db");
        let mut db = Connection::open(&path).unwrap();
        migrate::run(&mut db, &migrate::SERVER[..2], &FixedClock::at(T0)).unwrap();
        db.execute_batch(include_str!("../saved/server/0002.sql"))
            .unwrap();
        drop(db);
        let store = on_disk(&path).unwrap();
        assert_eq!(store.migrations_applied(), migrate::SERVER.len() - 2);
        assert_eq!(
            store.roots().unwrap(),
            [("Invented music".into(), "/invented/music".into())]
        );
        assert!(!store.watching().unwrap());
    }

    #[test]
    fn migrating_schema_three_backfills_session_roles_and_permissions() {
        use ritornel_contract::{PermissionSet, TokenRole};

        let scratch = Scratch::new();
        let path = scratch.path().join("server.db");
        let mut db = Connection::open(&path).unwrap();
        migrate::run(&mut db, &migrate::SERVER[..3], &FixedClock::at(T0)).unwrap();
        db.execute_batch(include_str!("../saved/server/0003.sql"))
            .unwrap();
        drop(db);

        let store = on_disk(&path).unwrap();
        assert_eq!(store.migrations_applied(), migrate::SERVER.len() - 3);
        let rows: Vec<(String, Option<String>, String)> = store
            .reader
            .call(|connection| {
                let mut stmt = connection
                    .prepare("SELECT label, role, permissions_json FROM session ORDER BY id")?;
                let mapped =
                    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
                Ok(mapped.collect::<Result<_, _>>()?)
            })
            .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].0, "local owner");
        assert_eq!(rows[0].1.as_deref(), Some("owner"));
        assert_eq!(
            permissions_from_json(&rows[0].2).unwrap(),
            PermissionSet::for_role(TokenRole::Owner)
        );
        assert_eq!(rows[1].0, "Invented desk");
        assert_eq!(rows[1].1.as_deref(), Some("personal"));
        assert_eq!(
            permissions_from_json(&rows[1].2).unwrap(),
            PermissionSet::for_role(TokenRole::Personal)
        );
        assert_eq!(rows[2].0, "Invented guest");
        assert_eq!(rows[2].1.as_deref(), Some("guest"));
        assert_eq!(
            permissions_from_json(&rows[2].2).unwrap(),
            PermissionSet::for_role(TokenRole::Guest)
        );
    }

    #[test]
    fn migrating_schema_five_keeps_the_encodes_and_ends_the_packaged_jobs() {
        use crate::JobState;
        let scratch = Scratch::new();
        let path = scratch.path().join("server.db");
        let mut db = Connection::open(&path).unwrap();
        migrate::run(&mut db, &migrate::SERVER[..5], &FixedClock::at(T0)).unwrap();
        db.execute_batch(include_str!("../saved/server/0005.sql"))
            .unwrap();
        drop(db);

        let store = on_disk(&path).unwrap();
        assert_eq!(store.migrations_applied(), migrate::SERVER.len() - 5);
        let (entries, pins, hints) = store
            .read(|db| {
                let entries: Vec<(i64, String, i64, i64)> = db
                    .prepare(
                        "SELECT id, cache_key, size_bytes, last_used_at_ms FROM transcode_entry",
                    )?
                    .query_map([], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                    })?
                    .collect::<Result<_, _>>()?;
                let count = |table: &str| {
                    db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                        row.get::<_, i64>(0)
                    })
                };
                Ok((
                    entries,
                    count("transcode_pin")?,
                    count("transcode_size_hint")?,
                ))
            })
            .unwrap();
        assert_eq!(entries, [(3, "1".repeat(64), 1000, 1_794_776_500_000)]);
        assert_eq!((pins, hints), (0, 1));

        let job = |n: u8| store.job(Id::from_bytes([n; 16])).unwrap().unwrap();
        // Queued and running, for a layer that is gone.
        for n in [0xc1, 0xc2] {
            let job = job(n);
            assert_eq!(job.state, JobState::Cancelled);
            assert!(job.finished_at_ms.is_some());
        }
        // An encode to warm the cache with is still to do.
        assert_eq!(job(0xc3).state, JobState::Queued);
        // A finished one keeps its row and has no result to read.
        let finished = job(0xc4);
        assert_eq!(finished.state, JobState::Succeeded);
        assert_eq!(
            (finished.finished_at_ms, finished.checkpoint_json),
            (Some(1_794_776_420_000), None)
        );
        // Another kind of job is not touched.
        assert_eq!(
            job(0xc5).checkpoint_json.as_deref(),
            Some(r#"{"kept":true}"#)
        );
    }

    #[test]
    fn migrating_schema_four_gives_everything_played_to_the_servers_own_player() {
        use crate::playback::Repeat;
        let scratch = Scratch::new();
        let path = scratch.path().join("server.db");
        let mut db = Connection::open(&path).unwrap();
        migrate::run(&mut db, &migrate::SERVER[..4], &FixedClock::at(T0)).unwrap();
        db.execute_batch(include_str!("../saved/server/0004.sql"))
            .unwrap();
        // Each row as it was, with its column names, but for what is new.
        let rows =
            |db: &Connection, table: &str| -> Vec<std::collections::BTreeMap<String, String>> {
                let columns: Vec<String> = db
                    .prepare("SELECT name FROM pragma_table_info(?1)")
                    .unwrap()
                    .query_map([table], |row| row.get(0))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                let quoted: Vec<String> = columns
                    .iter()
                    .map(|name| format!("quote({name})"))
                    .collect();
                db.prepare(&format!(
                    "SELECT {} FROM {table} ORDER BY id",
                    quoted.join(", ")
                ))
                .unwrap()
                .query_map([], |row| {
                    columns
                        .iter()
                        .enumerate()
                        .map(|(at, name)| Ok((name.clone(), row.get(at)?)))
                        .collect()
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
            };
        let tables = [
            "queue_entry",
            "playback_session",
            "listen_staging",
            "outbox",
        ];
        let before = tables.map(|table| rows(&db, table));
        drop(db);

        let store = on_disk(&path).unwrap();
        assert_eq!(store.migrations_applied(), migrate::SERVER.len() - 4);
        let db = Connection::open(&path).unwrap();
        for (table, before) in tables.iter().zip(before) {
            assert!(!before.is_empty(), "{table}");
            let mut after = rows(&db, table);
            for row in &mut after {
                if *table != "outbox" {
                    assert_eq!(
                        row.remove("player_pid").as_deref(),
                        Some("X'01020304050607080910111213141516'"),
                        "{table}"
                    );
                }
                if *table == "listen_staging" {
                    assert_eq!(row.remove("device_kind").as_deref(), Some("NULL"));
                    assert_eq!(row.remove("via").as_deref(), Some("NULL"));
                }
            }
            assert_eq!(after, before, "{table}");
        }
        let left: i64 = db
            .query_row(
                "SELECT (SELECT count(*) FROM sqlite_schema WHERE name GLOB '*_before')
                      + (SELECT count(*) FROM pragma_foreign_key_check)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
        // The move under way is the server's own player's, as is the last
        // one loaded.
        let settings: Vec<(String, String)> = db
            .prepare(
                "SELECT key, value_json FROM server_setting WHERE key GLOB 'handoff.*' ORDER BY key",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let own = "01020304-0506-0708-0910-111213141516";
        assert_eq!(
            settings,
            [
                (
                    format!("handoff.load.{own}"),
                    "\"78787878-7878-7878-7878-787878787878\"".to_owned()
                ),
                (
                    format!("handoff.take.{own}.79797979-7979-7979-7979-797979797979"),
                    "{\"taken\":true}".to_owned()
                ),
            ]
        );

        // And the player finds all of it.
        let player = store.identity().unwrap().unwrap().server_id;
        assert_eq!(player.to_string(), own);
        let entries = store.queue(player).unwrap();
        assert_eq!(
            entries.iter().map(|entry| entry.row).collect::<Vec<_>>(),
            [4, 9]
        );
        assert_eq!(entries[1].failed_reason.as_deref(), Some("missing"));
        let session = store.playback_session(player).unwrap();
        assert_eq!(
            (session.current, session.position_ms, session.queue_revision),
            (Some(4), 65_000, 12)
        );
        assert_eq!(
            (
                session.volume,
                session.muted,
                session.shuffle,
                session.repeat
            ),
            (0.25, true, true, Repeat::All)
        );
        assert_eq!(store.reserve_entry_rows(3).unwrap(), 10);
        assert_eq!(store.reserve_entry_rows(1).unwrap(), 13);
        // The listen a crash left open is closed as its own, and resumed.
        let open = Id::from_bytes([0xd2; 16]);
        assert_eq!(store.close_crashed_listens().unwrap(), [open]);
        let closed = store.staged_listen(open).unwrap().unwrap();
        assert_eq!(closed.started.player, player);
        assert_eq!(closed.ended.unwrap().end_position_ms, 60_000);
        let session = store.playback_session(player).unwrap();
        assert_eq!(
            (session.resume_listen, session.position_ms),
            (Some(open), 60_000)
        );
        assert_eq!(store.undelivered_listens().unwrap(), 2);
    }

    /// A server records its identity before it has a player, so a queue or a
    /// session with no identity is a file made by hand. Nothing in it is
    /// given away or dropped; without them, it is taken forward.
    #[test]
    fn migrating_schema_four_with_no_identity_stops_at_a_queue_or_a_session_and_keeps_both() {
        let refused = [
            "DELETE FROM server_identity",
            "DELETE FROM server_identity; DELETE FROM playback_session",
            "DELETE FROM server_identity; DELETE FROM playback_session;
             DELETE FROM queue_entry;
             INSERT INTO playback_session (id, updated_at_ms) VALUES (1, 0)",
        ];
        let at_four = |path: &Path, change: &str| {
            let mut db = Connection::open(path).unwrap();
            migrate::run(&mut db, &migrate::SERVER[..4], &FixedClock::at(T0)).unwrap();
            db.execute_batch(include_str!("../saved/server/0004.sql"))
                .unwrap();
            db.execute_batch(change).unwrap();
        };
        let held = |path: &Path| -> (i64, i64, i64, i64) {
            Connection::open(path)
                .unwrap()
                .query_row(
                    "SELECT (SELECT max(version) FROM schema_migration),
                            (SELECT count(*) FROM queue_entry),
                            (SELECT count(*) FROM playback_session),
                            (SELECT count(*) FROM listen_staging)",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap()
        };
        for change in refused {
            let scratch = Scratch::new();
            let path = scratch.path().join("server.db");
            at_four(&path, change);
            let before = held(&path);
            assert_eq!(before.0, 4);
            let opened = on_disk(&path);
            assert!(
                matches!(opened, Err(Error::MigrationFailed { version: 5, .. })),
                "{change}: {opened:?}"
            );
            assert_eq!(held(&path), before, "{change}");
        }

        // With neither, there is nothing to give: the listens staged say
        // whose they are.
        let scratch = Scratch::new();
        let path = scratch.path().join("server.db");
        at_four(
            &path,
            "DELETE FROM server_identity; DELETE FROM playback_session; DELETE FROM queue_entry",
        );
        let store = on_disk(&path).unwrap();
        assert_eq!(store.schema_version(), crate::SERVER_SCHEMA_VERSION);
        let own = "01020304-0506-0708-0910-111213141516".parse().unwrap();
        for listen in [0xd1, 0xd2] {
            let staged = store
                .staged_listen(Id::from_bytes([listen; 16]))
                .unwrap()
                .unwrap();
            assert_eq!(staged.started.player, own);
        }

        // As is a database with nothing in it.
        let scratch = Scratch::new();
        let path = scratch.path().join("server.db");
        let mut db = Connection::open(&path).unwrap();
        migrate::run(&mut db, &migrate::SERVER[..4], &FixedClock::at(T0)).unwrap();
        drop(db);
        assert_eq!(
            on_disk(&path).unwrap().schema_version(),
            crate::SERVER_SCHEMA_VERSION
        );
    }

    #[test]
    fn a_session_is_on_no_entry_but_its_players_own() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let place = |player: i64, entry: i64| {
            store.transact(move |transaction, _, _| {
                Ok(transaction.execute(
                    "UPDATE playback_session SET current_entry_id = ?2 WHERE id = ?1",
                    (player, entry),
                )?)
            })
        };
        store
            .transact(|transaction, _, _| {
                Ok(transaction.execute_batch(
                    "INSERT INTO playback_session (id, player_pid, updated_at_ms)
                     VALUES (1, randomblob(16), 0), (2, randomblob(16), 0);
                     INSERT INTO queue_entry
                       (id, player_pid, public_id, appearance_pid, position, context_kind,
                        added_at_ms)
                     SELECT id, player_pid, zeroblob(16), zeroblob(16), 1, 'manual', 0
                     FROM playback_session;",
                )?)
            })
            .unwrap();
        assert!(place(1, 1).is_ok());
        assert!(place(1, 2).is_err());
        assert!(place(2, 1).is_err());
        assert!(place(2, 2).is_ok());
    }

    #[test]
    fn the_words_a_staged_listen_takes_are_the_contracts() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let sql: String = store
            .reader
            .call(|db| {
                Ok(db.query_row(
                    "SELECT sql FROM sqlite_schema WHERE name = 'listen_staging'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        let list = |words: Vec<&str>| format!("IN ('{}')", words.join("', '"));
        let kinds = ritornel_contract::DeviceKind::ALL;
        let vias = ritornel_contract::PlayedVia::ALL;
        for expected in [
            list(kinds.iter().map(|kind| kind.as_str()).collect()),
            list(vias.iter().map(|via| via.as_str()).collect()),
        ] {
            assert!(sql.contains(&expected), "{expected} in {sql}");
        }
    }

    #[test]
    fn the_identity_and_the_credential_survive_a_restart() {
        let scratch = Scratch::new();
        let path = scratch.path().join("server.db");

        let store = on_disk(&path).unwrap();
        assert_eq!(store.migrations_applied(), migrate::SERVER.len());
        let (first, token) = store.ensure_identity("desk").unwrap();
        let token = token.unwrap();
        store.close().unwrap();
        assert!(!scratch.path().join("server.db-wal").exists());

        let store = on_disk(&path).unwrap();
        assert_eq!(store.migrations_applied(), 0);
        assert_eq!(store.schema_version(), crate::SERVER_SCHEMA_VERSION);
        let (second, none) = store.ensure_identity("desk").unwrap();
        assert_eq!(second, first);
        assert!(none.is_none());
        assert!(store.is_local_credential(&token).unwrap());
        assert_eq!(sessions(&store).len(), 1);
    }

    #[test]
    fn the_schema_rules_hold_one_identity_and_closed_value_lists() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        store.ensure_identity("desk").unwrap();
        for refused in [
            "INSERT INTO server_identity (id, server_id, signing_key, public_key, name, created_at_ms)
             VALUES (2, zeroblob(16), zeroblob(32), zeroblob(32), 'second', 0)",
            "INSERT INTO session (public_id, subject_kind, label, kind, token_hash, created_at_ms)
             VALUES (zeroblob(16), 'person', 'x', 'admin', x'01', 0)",
            "INSERT INTO session (public_id, subject_kind, label, kind, token_hash, created_at_ms)
             VALUES (zeroblob(16), 'robot', 'x', 'full', x'01', 0)",
            "INSERT INTO session (public_id, subject_kind, label, kind, token_hash, created_at_ms)
             VALUES (zeroblob(16), 'person', 'x', 'full', x'01', 'a string')",
        ] {
            let result = store
                .writer
                .call(move |connection| Ok(connection.execute(refused, [])?));
            assert!(result.is_err(), "{refused}");
        }
    }

    /// Changes a closed database behind the program's back.
    fn tamper(path: &Path, sql: &str) {
        Connection::open(path).unwrap().execute_batch(sql).unwrap();
    }

    #[test]
    fn a_database_whose_migration_has_changed_is_not_opened() {
        let scratch = Scratch::new();
        let path = scratch.path().join("server.db");
        on_disk(&path).unwrap().close().unwrap();
        tamper(
            &path,
            "UPDATE schema_migration SET checksum = x'00' WHERE version = 1",
        );
        let refused = on_disk(&path);
        assert!(
            matches!(refused, Err(Error::ChangedMigration { version: 1 })),
            "{refused:?}"
        );
    }

    #[test]
    fn a_database_from_a_newer_program_is_not_opened() {
        let scratch = Scratch::new();
        let path = scratch.path().join("server.db");
        on_disk(&path).unwrap().close().unwrap();
        tamper(
            &path,
            "INSERT INTO schema_migration SELECT max(version) + 1, 'from_the_future', x'00', 0 FROM schema_migration",
        );
        tamper(&path, "PRAGMA journal_mode = DELETE");
        let before = std::fs::read(&path).unwrap();
        let refused = on_disk(&path);
        assert!(
            matches!(refused, Err(Error::NewerSchema { found, known }) if known == crate::SERVER_SCHEMA_VERSION && found == known + 1),
            "{refused:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        for extension in ["db-wal", "db-shm"] {
            assert!(!path.with_extension(extension).try_exists().unwrap());
        }
    }
}
