//! `server.db`: what describes this machine. In this layer that is the
//! server's identity and the local credential's session. See "Storage split"
//! in docs/internals/server.md and "Server identity and hub role" in
//! docs/internals/linking.md.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ValueRef};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};

use crate::migrate::{self, Migrated};
use crate::secret::SigningKey;
use crate::sql_row;
use crate::sql_row::SelectSpec;
use crate::sqlite::{self, Location, Reader, Writer};
use crate::{Clock, Entropy, Error, Id, SessionToken, new_id};

/// The `server_setting` row that says whether the hub watches its folders.
/// Absent means it does.
const WATCH_SETTING: &str = "library.watch";

/// The `server_setting` row that says when this server keeps its machine
/// from sleeping for its linked servers. Absent means the default.
const AWAKE_SETTING: &str = "link.awake";

/// The `server_setting` row that holds saved CD ripping defaults. Absent means
/// defaults (or startup config).
const RIPPING_SETTING: &str = "discs.ripping";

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
    /// Server settings (`awake` and/or `ripping`) updated atomically.
    ServerSettings {
        /// When to keep the machine awake for linked servers.
        awake: Option<ritornel_contract::Awake>,
        /// Ripping default overrides merged into `discs.ripping`.
        ripping: Option<ritornel_contract::SetRippingSettingsParams>,
    },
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

fn read_ripping_settings(
    connection: &Connection,
) -> Result<ritornel_contract::SetRippingSettingsParams, Error> {
    let value: Option<String> = connection
        .query_row(
            "SELECT value_json FROM server_setting WHERE key = ?1",
            [RIPPING_SETTING],
            sql_row::scalar,
        )
        .optional()?;
    match value {
        Some(value) => serde_json::from_str(&value)
            .map_err(|_| Error::Invalid("the stored ripping settings cannot be read")),
        None => Ok(ritornel_contract::SetRippingSettingsParams::default()),
    }
}

fn patch_ripping_settings(
    connection: &Connection,
    patch: &ritornel_contract::SetRippingSettingsParams,
) -> Result<(), Error> {
    let mut stored = read_ripping_settings(connection)?;
    match &patch.output_dir {
        ritornel_contract::Patch::Omit => {}
        ritornel_contract::Patch::Clear => stored.output_dir = ritornel_contract::Patch::Omit,
        ritornel_contract::Patch::Set(dir) => {
            stored.output_dir = ritornel_contract::Patch::Set(dir.clone());
        }
    }
    if let Some(v) = patch.rip_mode {
        stored.rip_mode = Some(v);
    }
    if let Some(v) = patch.output_format {
        stored.output_format = Some(v);
    }
    if let Some(v) = patch.flac_compression {
        stored.flac_compression = Some(v);
    }
    if let Some(v) = patch.gap_mode {
        stored.gap_mode = Some(v);
    }
    if let Some(v) = patch.compute_replaygain {
        stored.compute_replaygain = Some(v);
    }
    if let Some(v) = patch.deemphasize {
        stored.deemphasize = Some(v);
    }
    if let Some(v) = patch.write_cue {
        stored.write_cue = Some(v);
    }
    if let Some(v) = patch.write_log {
        stored.write_log = Some(v);
    }
    if let Some(v) = patch.strict_edges {
        stored.strict_edges = Some(v);
    }
    if let Some(v) = patch.auto_lookup {
        stored.auto_lookup = Some(v);
    }
    if let Some(v) = patch.eject_after_rip {
        stored.eject_after_rip = Some(v);
    }
    if let Some(v) = &patch.naming_template {
        stored.naming_template = Some(v.clone());
    }
    let value = serde_json::to_string(&stored)
        .map_err(|_| Error::Invalid("the ripping settings could not be written"))?;
    connection.execute(
        "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
        (RIPPING_SETTING, value),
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

sql_row! {
    struct ServerIdentityRow {
        server_uuid: [u8; 16],
        public_key: [u8; 32],
        name: String,
        role: Role,
        library_uuid: Option<[u8; 16]>,
        created_at_ms: i64,
    }
}

/// An open `server.db`: one write connection on a thread of its own, and a
/// lazy pool of read-only connections for reads.
#[derive(Debug)]
pub struct ServerStore {
    location: Location,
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
    /// Next `queue_entry.id` row number for this server's queues, serialised
    /// across its players so each player's rows stay distinct and never
    /// collide even as both write at once.
    next_entry_row: AtomicI64,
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
        location.ensure_owner_only(false)?;
        let reader = Reader::open(&location);
        Ok(Self {
            location,
            writer,
            reader,
            clock,
            entropy,
            migrated,
            cancels: Arc::default(),
            next_entry_row: AtomicI64::new(1),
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
        location.ensure_owner_only(true)?;
        let writer = Writer::start(&location, "server.db writer", migrate::SERVER)?;
        let file_backed = matches!(location, Location::File(_));
        let migrated = {
            let clock = Arc::clone(&clock);
            writer.call(move |connection| {
                let migrated = migrate::run(connection, migrate::SERVER, &*clock)?;
                if file_backed {
                    sqlite::optimize_on_open(connection);
                }
                Ok(migrated)
            })?
        };
        location.ensure_owner_only(false)?;
        let reader = Reader::open(&location);
        Ok(Self {
            location,
            writer,
            reader,
            clock,
            entropy,
            migrated,
            cancels: Arc::default(),
            next_entry_row: AtomicI64::new(1),
        })
    }

    pub(crate) fn location(&self) -> &Location {
        &self.location
    }

    /// Reserves `count` consecutive `queue_entry.id` row numbers on this store
    /// so concurrent players never collide on `id`.
    pub fn reserve_entry_rows(&self, count: usize) -> Result<i64, Error> {
        let count = i64::try_from(count).map_err(|_| Error::Invalid("too many queue entries"))?;
        let stored: i64 = self.read(|connection| {
            Ok(connection.query_row(
                "SELECT coalesce(max(id), 0) FROM queue_entry",
                [],
                crate::sql_row::scalar,
            )?)
        })?;
        let min_first = stored
            .checked_add(1)
            .ok_or(Error::Invalid("queue entry row IDs exhausted"))?;
        self.next_entry_row
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                cur.max(min_first).checked_add(count)
            })
            .map(|prev| prev.max(min_first))
            .map_err(|_| Error::Invalid("queue entry row IDs exhausted"))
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
                   (id, server_uuid, secret_signing_key, public_key, name, created_at_ms)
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
                    "SELECT secret_signing_key FROM server_identity WHERE id = 1",
                    [],
                    sql_row::scalar::<[u8; 32]>,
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
                sql_row::scalar,
            )?;
            if identity.role != Role::Unassigned || has_hub_link {
                return Err(Error::Invalid(
                    "this server already holds a library or is linked to a hub",
                ));
            }
            transaction.execute(
                "UPDATE server_identity SET role = 'hub', library_uuid = ?1 WHERE id = 1",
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
                    sql_row::scalar,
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
                    sql_row::scalar,
                )
                .optional()?;
            value
                .map(|value| serde_json::from_str(&value))
                .transpose()
                .map_err(|_| Error::Invalid("the stored wake setting cannot be read"))
        })
    }

    /// Saved CD ripping default overrides (`discs.ripping`), if any have been
    /// set by `server.setSettings`.
    pub fn ripping_settings(&self) -> Result<ritornel_contract::SetRippingSettingsParams, Error> {
        self.reader.call(read_ripping_settings)
    }

    /// Turns watching on or off, for this machine.
    pub fn set_watching(&self, on: bool) -> Result<(), Error> {
        self.writer
            .call(move |connection| set_watching(connection, on))
    }

    /// Checks an existing command receipt in `server.db`. Returns
    /// `Ok(Some(result_json))` on identical replay,
    /// `Err(Error::IdempotencyMismatch)` when the ID was used with different
    /// parameters, or `Ok(None)` if no receipt exists yet.
    pub fn command_receipt(&self, command: crate::Command) -> Result<Option<String>, Error> {
        self.reader
            .call(move |connection| crate::jobs::receipt(connection, &command))
    }

    /// Records a command receipt in `server.db` (idempotent on identical
    /// replay, refusing conflicting parameters).
    pub fn record_command_receipt(
        &self,
        command: crate::Command,
        method: &'static str,
        result_json: String,
    ) -> Result<(), Error> {
        self.transact(move |transaction, now_ms, _| {
            if crate::jobs::receipt(transaction, &command)?.is_some() {
                return Ok(());
            }
            crate::jobs::record_receipt(transaction, &command, method, &result_json, now_ms)
        })
    }

    /// Reads an arbitrary JSON setting value from `server_setting`.
    pub fn read_server_setting(&self, key: &'static str) -> Result<Option<String>, Error> {
        self.reader.call(move |connection| {
            let value: Option<String> = connection
                .query_row(
                    "SELECT value_json FROM server_setting WHERE key = ?1",
                    [key],
                    sql_row::scalar,
                )
                .optional()?;
            Ok(value)
        })
    }

    /// Updates or deletes a `server_setting` entry atomically.
    pub fn update_server_setting(
        &self,
        key: &'static str,
        transform: impl FnOnce(Option<String>) -> Result<Option<String>, Error> + Send + 'static,
    ) -> Result<(), Error> {
        self.transact(move |transaction, _, _| {
            let current: Option<String> = transaction
                .query_row(
                    "SELECT value_json FROM server_setting WHERE key = ?1",
                    [key],
                    sql_row::scalar,
                )
                .optional()?;
            match transform(current)? {
                Some(next) => {
                    transaction.execute(
                        "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
                         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
                        (key, next),
                    )?;
                }
                None => {
                    transaction.execute("DELETE FROM server_setting WHERE key = ?1", [key])?;
                }
            }
            Ok(())
        })
    }

    /// Atomically records a command receipt and updates a `server_setting`
    /// outbox row in one SQLite transaction. Returns `Ok(Some(stored))` on
    /// identical replay without modifying the setting, or `Ok(None)` after
    /// committing both the receipt and setting update.
    pub fn record_receipt_with_setting(
        &self,
        command: crate::Command,
        method: &'static str,
        result_json: String,
        key: &'static str,
        transform: impl FnOnce(Option<String>) -> Result<Option<String>, Error> + Send + 'static,
    ) -> Result<Option<String>, Error> {
        self.transact(move |transaction, now_ms, _| {
            if let Some(stored) = crate::jobs::receipt(transaction, &command)? {
                return Ok(Some(stored));
            }
            crate::jobs::record_receipt(transaction, &command, method, &result_json, now_ms)?;
            let current: Option<String> = transaction
                .query_row(
                    "SELECT value_json FROM server_setting WHERE key = ?1",
                    [key],
                    sql_row::scalar,
                )
                .optional()?;
            match transform(current)? {
                Some(next) => {
                    transaction.execute(
                        "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
                         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
                        (key, next),
                    )?;
                }
                None => {
                    transaction.execute("DELETE FROM server_setting WHERE key = ?1", [key])?;
                }
            }
            Ok(None)
        })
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
                SettingChange::ServerSettings { awake, ripping } => {
                    if let Some(awake) = awake {
                        set_awake(transaction, *awake)?;
                    }
                    if let Some(ripping) = ripping {
                        patch_ripping_settings(transaction, ripping)?;
                    }
                    true
                }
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

    /// The last backup this server wrote. Read apart from
    /// [`Self::last_backup_failure`], so one that cannot be read hides
    /// nothing of the other.
    pub fn last_backup(&self) -> Result<Option<BackupTaken>, Error> {
        self.backup_setting(BACKUP_TAKEN)
    }

    /// The last backup that failed, if none has been written since.
    pub fn last_backup_failure(&self) -> Result<Option<BackupFailed>, Error> {
        self.backup_setting(BACKUP_FAILED)
    }

    fn backup_setting<T: serde::de::DeserializeOwned + Send + 'static>(
        &self,
        key: &'static str,
    ) -> Result<Option<T>, Error> {
        self.reader.call(move |connection| {
            let json: Option<String> = connection
                .query_row(
                    "SELECT value_json FROM server_setting WHERE key = ?1",
                    [key],
                    sql_row::scalar,
                )
                .optional()?;
            Ok(json.map(|json| serde_json::from_str(&json)).transpose()?)
        })
    }

    /// Records a backup that was written. A failure before it is over. A
    /// reason this server does not know is refused, and nothing is changed.
    pub fn backup_taken(&self, taken: &BackupTaken) -> Result<(), Error> {
        if !ritornel_contract::BackupReason::parse(&taken.reason).is_known() {
            return Err(Error::Corrupt(
                "a backup reason this server does not know is not kept",
            ));
        }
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
                    "SELECT public_uuid
                     FROM session
                     WHERE is_local_owner = 1 AND revoked_at_ms IS NULL",
                    [],
                    sql_row::scalar::<[u8; 16]>,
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
                   WHERE is_local_owner = 1
                     AND secret_token_hash = ?1
                     AND revoked_at_ms IS NULL
                 )",
                [hash],
                sql_row::scalar,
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
                 WHERE is_local_owner = 1 AND revoked_at_ms IS NULL",
                [now_ms],
            )?;
            let token = issue_local_credential(&transaction, now_ms, &*entropy)?;
            publish(&token).map_err(Error::Publish)?;
            transaction.commit()?;
            Ok(token)
        })
    }

    /// Runs `work` in one write transaction, with the time it began.
    pub fn transact<T, F>(&self, work: F) -> Result<T, Error>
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

    /// Generates a new UUIDv7 using this store's clock and entropy source.
    pub fn new_id(&self) -> Result<Id, Error> {
        new_id(self.clock.now_ms(), &*self.entropy)
    }

    /// Runs a short read on a pooled read-only connection.
    pub fn read<T>(&self, work: impl FnOnce(&Connection) -> Result<T, Error>) -> Result<T, Error> {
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
    Ok(
        ServerIdentityRow::query_optional(connection, "FROM server_identity WHERE id = 1", [])?
            .map(|row| ServerIdentity {
                server_id: Id::from_bytes(row.server_uuid),
                public_key: row.public_key,
                name: row.name,
                role: row.role,
                library_id: row.library_uuid.map(Id::from_bytes),
                created_at_ms: row.created_at_ms,
            }),
    )
}

/// Encodes a permission set as a canonical JSON array of wire names. A set
/// holds only permissions this server knows, so no other is ever stored.
pub(crate) fn permissions_to_json(permissions: ritornel_contract::PermissionSet) -> String {
    serde_json::to_string(&permissions.to_vec()).unwrap_or_else(|_| "[]".to_owned())
}

/// Decodes a stored JSON array of permission names into a [`ritornel_contract::PermissionSet`],
/// which ignores a permission this server does not know.
pub(crate) fn permissions_from_json(raw: &str) -> Result<ritornel_contract::PermissionSet, Error> {
    let parsed: Vec<ritornel_contract::Permission> = serde_json::from_str(raw)?;
    Ok(ritornel_contract::PermissionSet::from_slice(&parsed))
}

/// Adds an `owner` session for the person at this machine (`is_local_owner = 1`).
/// Only the token's hash is stored.
fn issue_local_credential(
    transaction: &Transaction<'_>,
    now_ms: i64,
    entropy: &dyn Entropy,
) -> Result<SessionToken, Error> {
    let token = SessionToken::generate(entropy)?;
    let perms = permissions_to_json(ritornel_contract::PermissionSet::ALL);
    transaction.execute(
        "INSERT INTO session
           (public_uuid, actor_kind, label, is_local_owner, role, permissions_json,
            secret_token_hash, created_at_ms)
         VALUES (?1, 'person', ?2, 1, 'owner', ?3, ?4, ?5)",
        (
            new_id(now_ms, entropy)?.as_bytes(),
            LOCAL_CREDENTIAL_LABEL,
            &perms,
            token.hash(),
            now_ms,
        ),
    )?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, Verifier, VerifyingKey};

    use super::*;
    use crate::testing::{CountingEntropy, FixedClock};
    use crate::{OsEntropy, SystemClock};

    const T0: i64 = 1_763_000_000_000;

    fn in_memory(clock: &Arc<FixedClock>) -> ServerStore {
        ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default())).unwrap()
    }

    fn on_disk(path: &Path) -> Result<ServerStore, Error> {
        ServerStore::open(path, Arc::new(SystemClock), Arc::new(OsEntropy))
    }

    sql_row! {
        #[derive(Debug, PartialEq, Eq)]
        struct Session {
            actor_kind: String,
            label: String,
            is_local_owner: bool,
            secret_token_hash: Vec<u8>,
            has_listener: bool = "listener_uuid IS NOT NULL",
            has_media_token: bool = "secret_media_token_hash IS NOT NULL",
            created_at_ms: i64,
            revoked_at_ms: Option<i64>,
        }
    }

    sql_row! {
        struct StoredKeyRow {
            secret_signing_key: [u8; 32],
            role: String,
            library_uuid: Option<Vec<u8>>,
        }
    }

    fn sessions(store: &ServerStore) -> Vec<Session> {
        store
            .reader
            .call(|connection| {
                Ok(Session::query_all(
                    connection,
                    "FROM session ORDER BY id",
                    [],
                )?)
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
                actor_kind: "person".to_owned(),
                label: "local owner".to_owned(),
                is_local_owner: true,
                secret_token_hash: token.hash().to_vec(),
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
        let stored = store
            .reader
            .call(|connection| {
                Ok(StoredKeyRow::query_one(
                    connection,
                    "FROM server_identity",
                    [],
                )?)
            })
            .unwrap();
        let signature =
            ed25519_dalek::SigningKey::from_bytes(&stored.secret_signing_key).sign(b"nonce");
        VerifyingKey::from_bytes(&identity.public_key)
            .unwrap()
            .verify(b"nonce", &signature)
            .unwrap();
        // A new server claims no library.
        assert_eq!(
            (stored.role.as_str(), stored.library_uuid),
            ("unassigned", None)
        );
    }

    #[test]
    fn the_token_itself_is_nowhere_in_the_database() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let (_, token) = store.ensure_identity("desk").unwrap();
        let token = token.unwrap();
        let [session] = sessions(&store).try_into().unwrap();
        assert_eq!(session.secret_token_hash.len(), 32);
        assert_ne!(session.secret_token_hash, token.expose().as_bytes());

        let holding_it: i64 = store
            .reader
            .call(|connection| {
                Ok(connection.query_row(
                    "SELECT (SELECT count(*) FROM session
                             WHERE instr(hex(secret_token_hash), upper(?1)) OR label = ?1)
                          + (SELECT count(*) FROM server_setting WHERE instr(value_json, ?1))
                          + (SELECT count(*) FROM server_identity WHERE name = ?1)",
                    [token.expose()],
                    sql_row::scalar,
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
        assert_eq!(all.last().unwrap().secret_token_hash, new.hash());
        // The identity is not part of it.
        assert_eq!(store.identity().unwrap(), Some(identity));
    }

    #[cfg(unix)]
    #[test]
    fn server_db_file_mode_is_0600_on_create_and_reopen() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("server.db");
        let store = on_disk(&path).unwrap();
        store.ensure_identity("desk").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        store.close().unwrap();

        // Loosen mode on disk and verify reopening tightens it back to 0600.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let reopened = on_disk(&path).unwrap();
        let tightened = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(tightened, 0o600);
        reopened.close().unwrap();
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
                    "INSERT INTO playback_session (id, player_uuid, updated_at_ms)
                     VALUES (1, randomblob(16), 0), (2, randomblob(16), 0);
                     INSERT INTO queue_entry
                       (id, player_uuid, public_uuid, track_uuid, position, context_kind,
                        added_at_ms)
                     SELECT id, player_uuid, zeroblob(16), zeroblob(16), 1, 'manual', 0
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
                    "SELECT sql FROM sqlite_schema WHERE name = 'observation_outbox'",
                    [],
                    sql_row::scalar,
                )?)
            })
            .unwrap();
        for kind in ritornel_contract::HardwareKind::ALL {
            assert!(sql.contains(&format!("'{}'", kind.as_str())), "{kind:?}");
        }
        for via in ritornel_contract::PlayedVia::ALL {
            assert!(sql.contains(&format!("'{}'", via.as_str())), "{via:?}");
        }
        for platform in ritornel_contract::Platform::ALL {
            assert!(
                sql.contains(&format!("'{}'", platform.as_str())),
                "{platform:?}"
            );
        }
        for kind in crate::history_record::CaptureHardwareKind::ALL {
            assert!(sql.contains(&format!("'{}'", kind.as_str())), "{kind:?}");
        }
        for via in crate::history_record::CapturePlayedVia::ALL {
            assert!(sql.contains(&format!("'{}'", via.as_str())), "{via:?}");
        }
    }

    #[test]
    fn context_uuid_belongs_only_to_album_and_artist_contexts() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let inserts = [
            "INSERT INTO observation_outbox (
               observation_uuid, listener_uuid, played_on_server_uuid, player_uuid,
               track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
               source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
               start_reason, start_position_ms, track_duration_ms, context_kind,
               context_uuid, shuffle, checkpoint_position_ms, checkpoint_at_ms)
             VALUES (randomblob(16), zeroblob(16), zeroblob(16), randomblob(16),
               zeroblob(16), zeroblob(16), 'master', zeroblob(16), 1, 0, 0,
               zeroblob(16), 'user_pick', 0, 1000, ?1, ?2, 0, 0, 0)",
            "INSERT INTO queue_entry
               (player_uuid, public_uuid, track_uuid, position, context_kind,
                context_uuid, added_at_ms)
             VALUES (randomblob(16), randomblob(16), zeroblob(16), 1, ?1, ?2, 0)",
        ];
        for sql in inserts {
            for kind in ["manual", "album", "artist", "playlist", "query", "agent"] {
                let insert = |uuid: Option<[u8; 16]>| {
                    store.transact(move |transaction, _, _| {
                        Ok(transaction.execute(sql, (kind, uuid))?)
                    })
                };
                assert!(insert(None).is_ok(), "{kind} without a uuid: {sql}");
                let with_uuid = insert(Some([7; 16]));
                let takes_uuid = matches!(kind, "album" | "artist");
                assert_eq!(with_uuid.is_ok(), takes_uuid, "{kind} with a uuid: {sql}");
            }
        }
    }

    #[test]
    fn the_identity_and_the_credential_survive_a_restart() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("server.db");

        let store = on_disk(&path).unwrap();
        assert_eq!(store.migrations_applied(), migrate::SERVER.len());
        let (first, token) = store.ensure_identity("desk").unwrap();
        let token = token.unwrap();
        store.close().unwrap();
        assert!(!dir.path().join("server.db-wal").exists());

        let store = on_disk(&path).unwrap();
        assert_eq!(store.migrations_applied(), 0);
        assert_eq!(store.schema_version(), crate::SERVER_SCHEMA_VERSION);
        let (second, none) = store.ensure_identity("desk").unwrap();
        assert_eq!(second, first);
        assert!(none.is_none());
        assert!(store.is_local_credential(&token).unwrap());
        let all = sessions(&store);
        assert_eq!(all.len(), 1);
        assert!(all[0].is_local_owner);
    }

    #[test]
    fn the_schema_rules_hold_one_identity_and_closed_value_lists() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        store.ensure_identity("desk").unwrap();
        for refused in [
            "INSERT INTO server_identity (id, server_uuid, secret_signing_key, public_key, name, created_at_ms)
             VALUES (2, zeroblob(16), zeroblob(32), zeroblob(32), 'second', 0)",
            "INSERT INTO session (public_uuid, actor_kind, label, is_local_owner, secret_token_hash, created_at_ms)
             VALUES (randomblob(16), 'person', 'second owner', 1, randomblob(32), 0)",
            "INSERT INTO session (public_uuid, actor_kind, label, secret_token_hash, created_at_ms)
             VALUES (randomblob(16), 'robot', 'x', randomblob(32), 0)",
            "INSERT INTO session (public_uuid, actor_kind, label, secret_token_hash, created_at_ms)
             VALUES (randomblob(16), 'person', 'x', randomblob(32), 'a string')",
            "UPDATE schema_migration SET name = 'tampered' WHERE version = 1",
            "DELETE FROM schema_migration WHERE version = 1",
            "INSERT OR REPLACE INTO schema_migration (version, name, checksum, applied_at_ms)
             VALUES (1, 'tampered', zeroblob(32), 0)",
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
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("server.db");
        on_disk(&path).unwrap().close().unwrap();
        tamper(
            &path,
            "DROP TRIGGER schema_migration_no_update;
             UPDATE schema_migration SET checksum = zeroblob(32) WHERE version = 1;",
        );
        let refused = on_disk(&path);
        assert!(
            matches!(refused, Err(Error::ChangedMigration { version: 1 })),
            "{refused:?}"
        );
    }

    #[test]
    fn a_database_from_a_newer_program_is_not_opened() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("server.db");
        on_disk(&path).unwrap().close().unwrap();
        tamper(
            &path,
            "INSERT INTO schema_migration SELECT max(version) + 1, 'from_the_future', zeroblob(32), 0 FROM schema_migration",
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

    #[test]
    fn backup_taken_with_unknown_reason_changes_nothing() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let failed = BackupFailed {
            at_ms: T0,
            message: "the disk is full".to_owned(),
        };
        store.backup_failed(&failed).unwrap();
        let weekly = BackupTaken {
            at_ms: T0 + 1,
            path: "/srv/backups/weekly".to_owned(),
            reason: "weekly".to_owned(),
        };
        assert!(matches!(
            store.backup_taken(&weekly),
            Err(Error::Corrupt(_))
        ));
        assert_eq!(store.last_backup().unwrap(), None);
        assert_eq!(store.last_backup_failure().unwrap(), Some(failed));
    }
}
