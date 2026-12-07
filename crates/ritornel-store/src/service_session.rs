//! This server's session at an outside service, in `server.db`: the
//! account it is signed in to, the session key, and whether it scrobbles.
//! The key is a secret that does not expire and can change the account, so
//! it lives in the file that never leaves this machine, and its type cannot
//! be printed.

use std::fmt;

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::sql_row;
use crate::sql_row::SelectSpec;
use crate::{Error, Id, ServerStore};

/// A session key at a service. `Debug` prints a fixed redaction and there
/// is no `Display`: it reaches the outside only through [`expose`].
///
/// [`expose`]: ServiceKey::expose
#[derive(Clone, PartialEq, Eq)]
pub struct ServiceKey(String);

impl ServiceKey {
    /// Wraps a key.
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    /// The key itself. Take care what you do with it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ServiceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ServiceKey(<redacted>)")
    }
}

/// This server's session at one service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSession {
    /// The `service_account` in the library.
    pub account: Id,
    /// The account's name, as the service spells it.
    pub account_name: String,
    /// The session key.
    pub key: ServiceKey,
    /// Whether the account is a subscriber's.
    pub subscriber: bool,
    /// When it was signed in.
    pub signed_in_at_ms: i64,
    /// Plays from this time on are scrobbled; `None` scrobbles none.
    pub scrobble_from_ms: Option<i64>,
    /// The service refused the session: nothing is sent until a new
    /// sign-in.
    pub sign_in_again: bool,
}

sql_row! {
    struct ServiceSessionRow {
        service_account_uuid: [u8; 16],
        account_name: String,
        secret_session_key: String,
        subscriber: bool,
        signed_in_at_ms: i64,
        scrobble_from_ms: Option<i64>,
        sign_in_again: bool,
    }
}

/// Where a server runs: its machine and its data directory. Scrobbling is
/// bound to the one it was turned on in, so that a copy of the directory,
/// elsewhere on this machine or at the same path on another, is told apart
/// from it. See "Copied and restored data directories" in
/// docs/internals/history.md.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrobblingPlace {
    machine: String,
    data_dir: String,
}

impl ScrobblingPlace {
    /// The data directory `data_dir`, as the system resolves it, on the
    /// machine the system knows by `machine_id`. Only a hash of the ID is
    /// kept: it is the same for every program on the machine.
    pub fn new(machine_id: &str, data_dir: String) -> Self {
        let machine =
            blake3::derive_key("ritornel scrobbling place machine", machine_id.as_bytes());
        Self {
            machine: blake3::Hash::from_bytes(machine).to_hex().to_string(),
            data_dir,
        }
    }
}

/// The `server_setting` row that holds the [`ScrobblingPlace`] scrobbling to
/// `service` was turned on in, or JSON `null` in a backup's copy, which is
/// bound to none.
fn place_key(service: &str) -> String {
    format!("{service}.scrobbling_place")
}

fn forget_place(connection: &Connection, service: &str) -> Result<(), Error> {
    connection.execute(
        "DELETE FROM server_setting WHERE key = ?1",
        [place_key(service)],
    )?;
    Ok(())
}

fn keep_place(
    connection: &Connection,
    service: &str,
    place: Option<&ScrobblingPlace>,
) -> Result<(), Error> {
    connection.execute(
        "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
        (place_key(service), serde_json::to_string(&place)?),
    )?;
    Ok(())
}

/// Forgets the session at `service`. Whether there was one.
pub(crate) fn remove_session(connection: &Connection, service: &str) -> Result<bool, Error> {
    forget_place(connection, service)?;
    Ok(connection.execute("DELETE FROM service_session WHERE service = ?1", [service])? > 0)
}

/// Keeps the session at `service`, in place of any before it.
fn save_session(
    connection: &Connection,
    now_ms: i64,
    service: &str,
    account: Id,
    name: &str,
    key: &str,
    subscriber: bool,
) -> Result<(), Error> {
    connection.execute(
        "INSERT INTO service_session
           (service, service_account_uuid, account_name, secret_session_key, subscriber,
            signed_in_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (service) DO UPDATE SET
           service_account_uuid = excluded.service_account_uuid,
           account_name = excluded.account_name,
           secret_session_key = excluded.secret_session_key,
           subscriber = excluded.subscriber,
           signed_in_at_ms = excluded.signed_in_at_ms,
           scrobble_from_ms = CASE WHEN service_account_uuid = excluded.service_account_uuid
                                   THEN scrobble_from_ms END,
           sign_in_again = 0",
        rusqlite::params![service, account.as_bytes(), name, key, subscriber, now_ms],
    )?;
    Ok(())
}

/// Turns scrobbling to `service` on from `now_ms`, unless it is on, bound to
/// the place it is turned on in, or off and bound to none. Whether there is
/// a session to turn it on or off for.
pub(crate) fn set_scrobbling(
    connection: &Connection,
    service: &str,
    on_in: Option<&ScrobblingPlace>,
    now_ms: i64,
) -> Result<bool, Error> {
    let found = connection.execute(
        "UPDATE service_session
         SET scrobble_from_ms = CASE WHEN ?2 THEN coalesce(scrobble_from_ms, ?3) END
         WHERE service = ?1",
        rusqlite::params![service, on_in.is_some(), now_ms],
    )? > 0;
    if found && on_in.is_some() {
        keep_place(connection, service, on_in)?;
    } else {
        forget_place(connection, service)?;
    }
    Ok(found)
}

/// Turns scrobbling off for every session that scrobbles in `connection`,
/// a backup's copy of `server.db`, and marks it as bound to no place,
/// so that a server started on it sends nothing until the owner turns
/// scrobbling on again, and says why ([`ServerStore::check_scrobbling_place`]). A file with no
/// sessions table is left alone. Returns whether any session was marked.
pub fn unbind_copy(connection: &Connection) -> Result<bool, Error> {
    let is_server: bool = connection.query_row(
        "SELECT count(*) = 2 FROM sqlite_schema
         WHERE type = 'table' AND name IN ('service_session', 'server_setting')",
        [],
        sql_row::scalar,
    )?;
    if !is_server {
        return Ok(false);
    }
    let services: Vec<String> = connection
        .prepare("SELECT service FROM service_session WHERE scrobble_from_ms IS NOT NULL")?
        .query_map([], sql_row::scalar)?
        .collect::<Result<_, _>>()?;
    for service in &services {
        keep_place(connection, service, None)?;
    }
    connection.execute("UPDATE service_session SET scrobble_from_ms = NULL", [])?;
    Ok(!services.is_empty())
}

/// What a starting server found of where scrobbling to a service was turned
/// on. It is off after any but [`PlaceCheck::Same`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceCheck {
    /// Scrobbling was off already, or is on in this data directory on this
    /// machine.
    Same,
    /// It was turned on in another data directory or on another machine,
    /// which this one was copied or moved from.
    Moved {
        /// The data directory it was turned on in, which may be this one's
        /// path on the other machine.
        from: String,
    },
    /// This machine's identity, or where scrobbling was turned on, could not
    /// be read, so whether this is a copy cannot be told.
    Unknown,
    /// This was put back from a backup.
    Restored,
}

impl ServerStore {
    /// The session at `service`, if this server is signed in there.
    pub fn service_session(&self, service: &str) -> Result<Option<ServiceSession>, Error> {
        let service = service.to_owned();
        self.read(move |connection| {
            Ok(ServiceSessionRow::query_optional(
                connection,
                "FROM service_session WHERE service = ?1",
                [service],
            )?
            .map(|row| ServiceSession {
                account: Id::from_bytes(row.service_account_uuid),
                account_name: row.account_name,
                key: ServiceKey(row.secret_session_key),
                subscriber: row.subscriber,
                signed_in_at_ms: row.signed_in_at_ms,
                scrobble_from_ms: row.scrobble_from_ms,
                sign_in_again: row.sign_in_again,
            }))
        })
    }

    /// Keeps a new session at `service`, in place of any before it. For
    /// another account scrobbling starts off. Signed in again to the same
    /// account, as after the service refused the session, scrobbling stays
    /// as it was, from the time it was turned on, so the plays waiting to
    /// be sent are sent.
    pub fn save_service_session(
        &self,
        service: &str,
        account: Id,
        account_name: &str,
        key: &ServiceKey,
        subscriber: bool,
    ) -> Result<(), Error> {
        let (service, name, key) = (
            service.to_owned(),
            account_name.to_owned(),
            key.expose().to_owned(),
        );
        self.transact(move |transaction, now_ms, _| {
            save_session(
                transaction,
                now_ms,
                &service,
                account,
                &name,
                &key,
                subscriber,
            )
        })
    }

    /// As [`Self::save_service_session`], once for the command that finished
    /// signing in, and the call it was (`once`): its receipt, the account's
    /// name as JSON, is written with the session. The same command again,
    /// after a restart too, writes nothing, and the same ID with other params
    /// is refused as [`Error::CommandMismatch`]; [`Self::stored_result`]
    /// reads the receipt.
    ///
    /// `account` writes the account, in `library.db`, and is run only once
    /// the receipt is known to be missing, inside this store's write: no
    /// other receipt with this ID can be kept between the two, and a refused
    /// command writes nothing anywhere. A `library.db` write must never wait
    /// for this store, or the two would wait for each other.
    pub fn save_service_session_once(
        &self,
        once: (crate::Command, &'static str),
        service: &str,
        account: impl FnOnce() -> Result<Id, Error> + Send + 'static,
        account_name: &str,
        key: &ServiceKey,
        subscriber: bool,
    ) -> Result<(), Error> {
        let (service, name, key) = (
            service.to_owned(),
            account_name.to_owned(),
            key.expose().to_owned(),
        );
        let result = serde_json::to_string(&name)?;
        let (command, method) = once;
        self.transact(move |transaction, now_ms, _| {
            if crate::jobs::receipt(transaction, &command)?.is_some() {
                return Ok(());
            }
            save_session(
                transaction,
                now_ms,
                &service,
                account()?,
                &name,
                &key,
                subscriber,
            )?;
            crate::jobs::record_receipt(transaction, &command, method, &result, now_ms)
        })
    }

    /// Forgets the session at `service`. Whether there was one.
    pub fn remove_service_session(&self, service: &str) -> Result<bool, Error> {
        let service = service.to_owned();
        self.transact(move |transaction, _, _| remove_session(transaction, &service))
    }

    /// Turns scrobbling to `service` on, for plays from now on, bound to
    /// the place it is turned on in, or off. Turned on while it is on, it
    /// keeps the time it was turned on. Returns the session as it now is.
    pub fn set_scrobbling(
        &self,
        service: &str,
        on_in: Option<&ScrobblingPlace>,
    ) -> Result<Option<ServiceSession>, Error> {
        let (owned, on_in) = (service.to_owned(), on_in.cloned());
        self.transact(move |transaction, now_ms, _| {
            set_scrobbling(transaction, &owned, on_in.as_ref(), now_ms).map(|_| ())
        })?;
        self.service_session(service)
    }

    /// Checks, as a server starts in `place`, or on a machine whose identity
    /// it cannot read, that scrobbling to `service` was turned on there.
    /// Unless it is known to have been, it is turned off, so that two
    /// servers never send as one session: the owner turns it on again. A
    /// backup's mark is cleared once it has been found.
    pub fn check_scrobbling_place(
        &self,
        service: &str,
        place: Option<&ScrobblingPlace>,
    ) -> Result<PlaceCheck, Error> {
        let (service, place) = (service.to_owned(), place.cloned());
        self.transact(move |transaction, now_ms, _| {
            let stored: Option<String> = transaction
                .query_row(
                    "SELECT value_json FROM server_setting WHERE key = ?1",
                    [place_key(&service)],
                    sql_row::scalar,
                )
                .optional()?;
            let bound = stored
                .as_deref()
                .map(serde_json::from_str::<Option<ScrobblingPlace>>);
            if matches!(bound, Some(Ok(None))) {
                set_scrobbling(transaction, &service, None, now_ms)?;
                return Ok(PlaceCheck::Restored);
            }
            let on: bool = transaction
                .query_row(
                    "SELECT scrobble_from_ms IS NOT NULL FROM service_session WHERE service = ?1",
                    [&service],
                    sql_row::scalar,
                )
                .optional()?
                .unwrap_or(false);
            if !on {
                return Ok(PlaceCheck::Same);
            }
            let found = match (bound, place) {
                (Some(Ok(Some(bound))), Some(place)) if bound == place => {
                    return Ok(PlaceCheck::Same);
                }
                (Some(Ok(Some(bound))), Some(_)) => PlaceCheck::Moved {
                    from: bound.data_dir,
                },
                _ => PlaceCheck::Unknown,
            };
            set_scrobbling(transaction, &service, None, now_ms)?;
            Ok(found)
        })
    }

    /// Records that the service refused the session whose key is `key`,
    /// and when it first did, for the record's sign to say. A refusal of a
    /// session since replaced by a new sign-in changes nothing: the answer
    /// came late, and the new one is not refused.
    pub fn refuse_service_session(&self, service: &str, key: &str) -> Result<(), Error> {
        let (service, key) = (service.to_owned(), key.to_owned());
        self.transact(move |transaction, now_ms, _| {
            let refused = transaction.execute(
                "UPDATE service_session SET sign_in_again = 1
                 WHERE service = ?1 AND secret_session_key = ?2 AND sign_in_again = 0",
                [&service, &key],
            )?;
            if refused > 0 {
                transaction.execute(
                    "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
                     ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
                    (format!("{service}.refused_at_ms"), now_ms.to_string()),
                )?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::testing::{CountingEntropy, FixedClock};

    fn place(machine: &str, data_dir: &str) -> ScrobblingPlace {
        ScrobblingPlace::new(machine, data_dir.to_owned())
    }

    /// Where the tests turn scrobbling on.
    fn here() -> ScrobblingPlace {
        place("this machine", "/invented/data")
    }

    #[test]
    fn a_session_is_kept_scrobbling_is_turned_on_from_a_time_and_the_key_never_prints() {
        let clock = Arc::new(FixedClock::at(1_000));
        let store =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        assert_eq!(store.service_session("lastfm").unwrap(), None);
        let key = ServiceKey::new("SENTINEL_SESSION_KEY");
        let account = Id::from_bytes([7; 16]);
        store
            .save_service_session("lastfm", account, "someone", &key, false)
            .unwrap();
        let kept = store.service_session("lastfm").unwrap().unwrap();
        assert_eq!(
            (kept.account, kept.key.expose()),
            (account, "SENTINEL_SESSION_KEY")
        );
        assert_eq!(kept.scrobble_from_ms, None);
        assert!(!format!("{kept:?}").contains("SENTINEL"));

        clock.set(5_000);
        let on = store
            .set_scrobbling("lastfm", Some(&here()))
            .unwrap()
            .unwrap();
        assert_eq!(on.scrobble_from_ms, Some(5_000));
        clock.set(9_000);
        let again = store
            .set_scrobbling("lastfm", Some(&here()))
            .unwrap()
            .unwrap();
        assert_eq!(again.scrobble_from_ms, Some(5_000));
        let off = store.set_scrobbling("lastfm", None).unwrap().unwrap();
        assert_eq!(off.scrobble_from_ms, None);

        store
            .refuse_service_session("lastfm", "SENTINEL_SESSION_KEY")
            .unwrap();
        assert!(
            store
                .service_session("lastfm")
                .unwrap()
                .unwrap()
                .sign_in_again
        );
        store
            .save_service_session("lastfm", account, "someone", &key, false)
            .unwrap();
        assert!(
            !store
                .service_session("lastfm")
                .unwrap()
                .unwrap()
                .sign_in_again
        );
        assert!(store.remove_service_session("lastfm").unwrap());
        assert_eq!(store.service_session("lastfm").unwrap(), None);
    }

    /// A server signed in to an invented account, its scrobbling turned on
    /// in [`here`] at 5 s, and its clock.
    fn scrobbling_here() -> (ServerStore, Arc<FixedClock>) {
        let clock = Arc::new(FixedClock::at(5_000));
        let store =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let account = Id::from_bytes([7; 16]);
        store
            .save_service_session("lastfm", account, "someone", &ServiceKey::new("KEY"), false)
            .unwrap();
        store.set_scrobbling("lastfm", Some(&here())).unwrap();
        (store, clock)
    }

    fn scrobbling_since(store: &ServerStore) -> Option<i64> {
        let session = store.service_session("lastfm").unwrap().unwrap();
        session.scrobble_from_ms
    }

    #[test]
    fn scrobbling_that_is_off_is_not_checked() {
        let store = ServerStore::open_in_memory(
            Arc::new(FixedClock::at(1_000)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        let check = |at: Option<&ScrobblingPlace>| store.check_scrobbling_place("lastfm", at);
        // Signed out, then signed in with scrobbling off.
        assert_eq!(check(Some(&here())).unwrap(), PlaceCheck::Same);
        let account = Id::from_bytes([7; 16]);
        store
            .save_service_session("lastfm", account, "someone", &ServiceKey::new("KEY"), false)
            .unwrap();
        assert_eq!(check(Some(&here())).unwrap(), PlaceCheck::Same);
        assert_eq!(check(None).unwrap(), PlaceCheck::Same);
    }

    #[test]
    fn scrobbling_goes_on_only_in_the_directory_and_on_the_machine_it_was_turned_on_in() {
        for elsewhere in [
            place("this machine", "/copy"),
            // A raw copy at the same path on another machine.
            place("another machine", "/invented/data"),
            place("another machine", "/copy"),
        ] {
            let (store, clock) = scrobbling_here();
            let check = |at: &_| store.check_scrobbling_place("lastfm", Some(at)).unwrap();
            // Where it was turned on, every start goes on scrobbling.
            for _ in 0..2 {
                assert_eq!(check(&here()), PlaceCheck::Same);
            }
            assert_eq!(scrobbling_since(&store), Some(5_000));

            // Elsewhere it is turned off, and stays off until it is turned
            // on again there, from then on.
            let from = "/invented/data".to_owned();
            assert_eq!(check(&elsewhere), PlaceCheck::Moved { from });
            assert_eq!(scrobbling_since(&store), None);
            assert_eq!(check(&elsewhere), PlaceCheck::Same);
            assert_eq!(scrobbling_since(&store), None);
            clock.set(9_000);
            store.set_scrobbling("lastfm", Some(&elsewhere)).unwrap();
            assert_eq!(check(&elsewhere), PlaceCheck::Same);
            assert_eq!(scrobbling_since(&store), Some(9_000));
        }
    }

    #[test]
    fn scrobbling_bound_to_no_machine_is_turned_off_and_not_bound_to_where_it_starts() {
        // Nothing recorded, or nothing that reads as a place.
        for recorded in [None, Some("{}")] {
            let (store, clock) = scrobbling_here();
            store
                .transact(move |transaction, _, _| {
                    forget_place(transaction, "lastfm")?;
                    if let Some(recorded) = recorded {
                        transaction.execute(
                            "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)",
                            (place_key("lastfm"), recorded),
                        )?;
                    }
                    Ok(())
                })
                .unwrap();
            let check = || store.check_scrobbling_place("lastfm", Some(&here()));
            assert_eq!(check().unwrap(), PlaceCheck::Unknown, "{recorded:?}");
            assert_eq!(scrobbling_since(&store), None, "{recorded:?}");
            assert_eq!(check().unwrap(), PlaceCheck::Same);
            clock.set(9_000);
            store.set_scrobbling("lastfm", Some(&here())).unwrap();
            assert_eq!(check().unwrap(), PlaceCheck::Same);
            assert_eq!(scrobbling_since(&store), Some(9_000));
        }
    }

    #[test]
    fn scrobbling_is_turned_off_where_the_machine_cannot_be_told() {
        let (store, _) = scrobbling_here();
        let check = || store.check_scrobbling_place("lastfm", None).unwrap();
        assert_eq!(check(), PlaceCheck::Unknown);
        assert_eq!(scrobbling_since(&store), None);
        assert_eq!(check(), PlaceCheck::Same);
    }

    #[test]
    fn the_machines_identity_is_kept_only_as_a_hash() {
        let kept = serde_json::to_string(&here()).unwrap();
        assert!(!kept.contains("this machine"), "{kept}");
        assert!(kept.contains("/invented/data"), "{kept}");
    }

    #[test]
    fn signing_in_again_to_the_same_account_keeps_scrobbling_on_and_another_account_does_not() {
        let clock = Arc::new(FixedClock::at(1_000));
        let store =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let (someone, another) = (Id::from_bytes([7; 16]), Id::from_bytes([8; 16]));
        let sign_in = |account, name, key| {
            store
                .save_service_session("lastfm", account, name, &ServiceKey::new(key), false)
                .unwrap();
            store.service_session("lastfm").unwrap().unwrap()
        };
        sign_in(someone, "someone", "KEY_1");
        clock.set(5_000);
        store.set_scrobbling("lastfm", Some(&here())).unwrap();
        store.refuse_service_session("lastfm", "KEY_1").unwrap();

        // The same account, with a new key: on as before, from when it was
        // turned on, and no longer refused.
        clock.set(9_000);
        let again = sign_in(someone, "someone", "KEY_2");
        assert_eq!(
            (
                again.scrobble_from_ms,
                again.sign_in_again,
                again.key.expose()
            ),
            (Some(5_000), false, "KEY_2")
        );
        // Another account starts off.
        let other = sign_in(another, "another", "KEY_3");
        assert_eq!(other.scrobble_from_ms, None);
        // Off by the listener's choice, it stays off through a sign-in to
        // the same account.
        store.set_scrobbling("lastfm", Some(&here())).unwrap();
        store.set_scrobbling("lastfm", None).unwrap();
        assert_eq!(sign_in(another, "another", "KEY_4").scrobble_from_ms, None);
    }
}
