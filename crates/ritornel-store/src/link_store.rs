//! The link between a hub and a satellite, as `server.db` keeps it: on a
//! satellite the one `hub_link` row, and on a hub a session for each
//! satellite. See "Hub and satellites" in docs/internals/linking.md.

use crate::{InvalidationSet, WriteScope};
use rusqlite::{Connection, OptionalExtension, Transaction};

use ritornel_contract::{PermissionSet, TokenRole};

use crate::jobs::{receipt, record_receipt};
use crate::library_store::{OWN_PLAYER, add_player_endpoint};
use crate::server_store::{
    ServerIdentity, permissions_from_json, permissions_to_json, read_identity,
};
use crate::sql_row;
use crate::sql_row::SelectSpec;
use crate::{
    Client, Command, Error, Id, LibraryStore, ServerStore, SessionToken, WriteRequest, new_id,
};

/// What each command on a link is kept as, in its receipt. What it answers is
/// the link as it then is, so the receipt says only that it was carried out.
/// A stored word such as these names the kind of write as a namespace and an
/// action, cased as a method name is, and need not be a method that can be
/// called.
const JOIN_METHOD: &str = "link.join";
const UNLINK_METHOD: &str = "link.unlink";
const ROTATE_METHOD: &str = "link.rotate";
const RENEW_METHOD: &str = "link.renew";
const CARRIED_OUT: &str = "true";

/// A satellite's link to its hub.
#[derive(Debug, Clone)]
pub struct HubLink {
    /// The hub's server ID.
    pub hub: Id,
    /// The hub's public key, pinned when the satellite joined.
    pub hub_public_key: [u8; 32],
    /// The hub's display name, as it gave it. Untrusted text.
    pub hub_name: String,
    /// The library the hub holds.
    pub library_id: Id,
    /// The hub epoch when the satellite joined.
    pub hub_epoch: i64,
    /// Where the hub is reached, tried in order: `address:port`.
    pub routes: Vec<String>,
    /// The link session's token at the hub.
    pub token: SessionToken,
    /// When the satellite joined, as Unix milliseconds.
    pub linked_at_ms: i64,
}

impl HubLink {
    /// Whether `other` is a link to the same library at the same hub, under
    /// the same key.
    pub fn is_of(&self, other: &HubLink) -> bool {
        (self.hub, self.hub_public_key, self.library_id)
            == (other.hub, other.hub_public_key, other.library_id)
    }
}

/// One satellite's session at a hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSession {
    /// The session's public ID: the actor on what the satellite sends.
    pub session: Id,
    /// The satellite's server ID.
    pub peer: Id,
    /// The satellite's name when it joined. Untrusted text.
    pub label: String,
    /// Whether this peer last announced a player.
    pub has_player: bool,
    /// The public key the satellite proved it holds when it joined.
    pub public_key: [u8; 32],
    /// The SHA-256 of the session's token.
    pub token_hash: [u8; 32],
    /// The named role the session started from, if any.
    pub role: Option<TokenRole>,
    /// The permissions granted to this satellite's session.
    pub permissions: PermissionSet,
    /// When it was issued, as Unix milliseconds.
    pub created_at_ms: i64,
}

sql_row! {
    struct LinkSessionRow {
        public_uuid: [u8; 16],
        peer_server_uuid: [u8; 16],
        label: String,
        secret_token_hash: [u8; 32],
        created_at_ms: i64,
        peer_public_key: [u8; 32],
        role: Option<String>,
        permissions_json: String,
        has_player: bool = "EXISTS (SELECT 1 FROM server_setting WHERE key = 'player.' || hex(session.peer_server_uuid))",
    }
}

sql_row! {
    struct GrantRow {
        role: Option<String>,
        permissions_json: String,
    }
}

sql_row! {
    struct HubLinkRow {
        hub_server_uuid: [u8; 16],
        hub_public_key: [u8; 32],
        hub_name: String,
        library_uuid: [u8; 16],
        hub_epoch: i64,
        routes_json: String,
        secret_token: String,
        linked_at_ms: i64,
    }
}

impl ServerStore {
    /// This server's link to its hub, if it is a satellite.
    pub fn hub_link(&self) -> Result<Option<HubLink>, Error> {
        self.read(read_hub_link)
    }

    /// Makes this server a satellite of the hub `link` names, for the
    /// command `command`: records the link, the role, the library and the
    /// receipt in one transaction, and returns the identity as it now is.
    ///
    /// A satellite of that hub and library, under the key it pinned, has its
    /// link replaced: the token, the routes, the hub's epoch and its name. A
    /// server that holds a library, or is linked to another hub or library,
    /// is refused and left as it was. `None` if the command was carried out
    /// before, and changes nothing then.
    pub fn link_to_hub(
        &self,
        link: &HubLink,
        command: Command,
    ) -> Result<Option<ServerIdentity>, Error> {
        let link = link.clone();
        self.transact(move |transaction, now_ms, _| {
            if receipt(transaction, &command)?.is_some() {
                return Ok(None);
            }
            let identity =
                read_identity(transaction)?.ok_or(Error::Corrupt("a server with no identity"))?;
            match (identity.role, read_hub_link(transaction)?) {
                // Whoever the player played for is not this library's.
                (crate::Role::Unassigned, None) => {
                    transaction.execute("UPDATE playback_session SET listener_uuid = NULL", [])?;
                }
                (crate::Role::Satellite, Some(held)) if held.is_of(&link) => {}
                _ => {
                    return Err(Error::Invalid(
                        "this server already holds a library or is linked to another hub",
                    ));
                }
            }
            transaction.execute(
                "INSERT INTO hub_link
                   (id, hub_server_uuid, hub_public_key, hub_name, library_uuid, hub_epoch,
                    routes_json, secret_token, linked_at_ms)
                 VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (id) DO UPDATE SET
                   hub_name = excluded.hub_name, hub_epoch = excluded.hub_epoch,
                   routes_json = excluded.routes_json, secret_token = excluded.secret_token,
                   linked_at_ms = excluded.linked_at_ms",
                (
                    link.hub.as_bytes(),
                    link.hub_public_key,
                    &link.hub_name,
                    link.library_id.as_bytes(),
                    link.hub_epoch,
                    serde_json::to_string(&link.routes)?,
                    link.token.expose(),
                    link.linked_at_ms,
                ),
            )?;
            transaction.execute(
                "UPDATE server_identity SET role = 'satellite', library_uuid = ?1 WHERE id = 1",
                [link.library_id.as_bytes()],
            )?;
            record_receipt(transaction, &command, JOIN_METHOD, CARRIED_OUT, now_ms)?;
            read_identity(transaction)?
                .ok_or(Error::Corrupt("a server with no identity"))
                .map(Some)
        })
    }

    /// Ends this server's link to its hub, for the command `command`: the
    /// link is removed and the server holds no library, in one transaction.
    /// The player's listener goes too, since it is the hub's library's. Each
    /// listen staged and not delivered is marked as that library's, so that
    /// it waits for it and goes to no other (`due_deliveries`).
    ///
    /// Returns the identity as it now is, or `None` if the command was
    /// carried out before, and changes nothing then. A server with no link
    /// is refused as [`Error::NotFound`].
    pub fn unlink_from_hub(&self, command: Command) -> Result<Option<ServerIdentity>, Error> {
        self.transact(move |transaction, now_ms, _| {
            if receipt(transaction, &command)?.is_some() {
                return Ok(None);
            }
            let Some(link) = read_hub_link(transaction)? else {
                return Err(Error::NotFound("a link to a hub"));
            };
            mark_listens_of(transaction, link.library_id)?;
            transaction.execute("DELETE FROM hub_link WHERE id = 1", [])?;
            transaction.execute(
                "UPDATE server_identity SET role = 'unassigned', library_uuid = NULL WHERE id = 1",
                [],
            )?;
            transaction.execute("UPDATE playback_session SET listener_uuid = NULL", [])?;
            record_receipt(transaction, &command, UNLINK_METHOD, CARRIED_OUT, now_ms)?;
            read_identity(transaction)?
                .ok_or(Error::Corrupt("a server with no identity"))
                .map(Some)
        })
    }

    /// Replaces the token of this server's link with `new`, for the command
    /// `command`, if the link still holds `old`. Whether it did: a link
    /// ended or made again meanwhile is left as it is. `None` if the command
    /// was carried out before, and changes nothing then.
    pub fn replace_link_token(
        &self,
        old: &SessionToken,
        new: &SessionToken,
        command: Command,
    ) -> Result<Option<bool>, Error> {
        let (old, new) = (old.clone(), new.clone());
        self.transact(move |transaction, now_ms, _| {
            if receipt(transaction, &command)?.is_some() {
                return Ok(None);
            }
            let replaced = transaction.execute(
                "UPDATE hub_link SET secret_token = ?1 WHERE id = 1 AND secret_token = ?2",
                (new.expose(), old.expose()),
            )? > 0;
            if replaced {
                record_receipt(transaction, &command, ROTATE_METHOD, CARRIED_OUT, now_ms)?;
            }
            Ok(Some(replaced))
        })
    }

    /// Returns the recorded Ed25519 public key for a previously linked peer,
    /// if any, so key conflicts can be caught before redeeming an invite or
    /// updating the registry.
    pub fn peer_public_key(&self, peer: Id) -> Result<Option<[u8; 32]>, Error> {
        self.read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT peer_public_key FROM session
                     WHERE peer_server_uuid = ?1 AND peer_public_key IS NOT NULL
                     ORDER BY id DESC LIMIT 1",
                    [peer.as_bytes()],
                    sql_row::scalar,
                )
                .optional()?)
        })
    }

    /// Issues a link session for the satellite `peer`, which proved it
    /// holds `public_key`, labelled with its name, and returns its public ID
    /// and its token. The token is returned here only: the database keeps
    /// its hash. A session the satellite held before stays until the new one
    /// is confirmed ([`confirm_link_session`](Self::confirm_link_session)),
    /// so a satellite that joins again and cannot keep the new link has the
    /// one it had. A server ID that was linked with another key is refused, so an invite
    /// cannot take over a satellite that is linked already.
    pub fn issue_link_session(
        &self,
        peer: Id,
        public_key: [u8; 32],
        label: &str,
        role: Option<TokenRole>,
        permissions: PermissionSet,
    ) -> Result<(Id, SessionToken), Error> {
        let label = label.to_owned();
        // A role this server does not know is never kept.
        let role_name = role
            .map(|role| {
                role.known_str()
                    .ok_or(Error::Invalid("a token role this server does not know"))
            })
            .transpose()?;
        let permissions_json = permissions_to_json(permissions);
        self.transact(move |transaction, now_ms, entropy| {
            let known: Option<[u8; 32]> = transaction
                .query_row(
                    "SELECT peer_public_key FROM session
                     WHERE peer_server_uuid = ?1 AND peer_public_key IS NOT NULL
                     ORDER BY id DESC LIMIT 1",
                    [peer.as_bytes()],
                    sql_row::scalar,
                )
                .optional()?;
            if known.is_some_and(|known| known != public_key) {
                return Err(Error::Invalid(
                    "a server of this ID is linked already, with another key",
                ));
            }
            let token = SessionToken::generate(entropy)?;
            let session = new_id(now_ms, entropy)?;
            transaction.execute(
                "INSERT INTO session
                   (public_uuid, actor_kind, label, role, permissions_json, secret_token_hash,
                    created_at_ms, peer_server_uuid, peer_public_key)
                 VALUES (?1, 'server', ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                (
                    session.as_bytes(),
                    &label,
                    role_name,
                    &permissions_json,
                    token.hash(),
                    now_ms,
                    peer.as_bytes(),
                    public_key,
                ),
            )?;
            Ok((session, token))
        })
    }

    /// Issues another link session to the satellite that holds `current`,
    /// with the same key, name and grant, for the attempt `attempt`.
    /// `current`, and any other issued to it, stays until the new one is
    /// confirmed ([`confirm_link_session`](Self::confirm_link_session)).
    ///
    /// `None` if `current` is not a link session, or has been revoked. An
    /// attempt answered before is refused as [`Error::Invalid`]: its token
    /// is not kept, and another would be given to whoever sent it again.
    pub fn renew_link_session(
        &self,
        current: Id,
        attempt: Command,
    ) -> Result<Option<(Id, SessionToken)>, Error> {
        self.transact(move |transaction, now_ms, entropy| {
            if receipt(transaction, &attempt)?.is_some() {
                return Err(Error::Invalid("this renewal was answered before"));
            }
            let held: Option<i64> = transaction
                .query_row(
                    "SELECT id FROM session
                     WHERE public_uuid = ?1 AND revoked_at_ms IS NULL
                       AND peer_server_uuid IS NOT NULL",
                    [current.as_bytes()],
                    sql_row::scalar,
                )
                .optional()?;
            let Some(row) = held else {
                return Ok(None);
            };
            // Only a grant this server can read is carried on.
            let granted = GrantRow::query_one(transaction, "FROM session WHERE id = ?1", [row])?;
            granted.role.as_deref().map(known_role).transpose()?;
            permissions_from_json(&granted.permissions_json)?;
            let token = SessionToken::generate(entropy)?;
            let session = new_id(now_ms, entropy)?;
            transaction.execute(
                "INSERT INTO session
                   (public_uuid, actor_kind, label, role, permissions_json, secret_token_hash,
                    created_at_ms, peer_server_uuid, peer_public_key)
                 SELECT ?1, actor_kind, label, role, permissions_json, ?2, ?3,
                        peer_server_uuid, peer_public_key
                 FROM session WHERE id = ?4",
                (session.as_bytes(), token.hash(), now_ms, row),
            )?;
            record_receipt(transaction, &attempt, RENEW_METHOD, CARRIED_OUT, now_ms)?;
            Ok(Some((session, token)))
        })
    }

    /// The satellite that holds the link session `session` has used it:
    /// revokes the sessions issued to it before, and returns them. None for
    /// a session that has been revoked itself.
    pub fn confirm_link_session(&self, session: Id) -> Result<Vec<Id>, Error> {
        self.transact(move |transaction, now_ms, _| {
            revoke(
                transaction,
                now_ms,
                "EXISTS (
                    SELECT 1 FROM session AS used
                    WHERE used.public_uuid = ?2 AND used.revoked_at_ms IS NULL
                      AND used.peer_server_uuid = session.peer_server_uuid
                      AND used.id > session.id)",
                &[session.as_bytes()],
            )
        })
    }

    /// Revokes the link session `session`. Whether it was active.
    pub fn revoke_link_session(&self, session: Id) -> Result<bool, Error> {
        self.transact(move |transaction, now_ms, _| {
            let revoked = revoke(
                transaction,
                now_ms,
                "peer_server_uuid IS NOT NULL AND public_uuid = ?2",
                &[session.as_bytes()],
            )?;
            Ok(!revoked.is_empty())
        })
    }

    /// Ends the link of the satellite `peer`, for the command `command`:
    /// revokes every link session it holds, in one transaction with the
    /// receipt. What the library has of it, its listens above all, is not
    /// this file's and stays.
    ///
    /// Returns the sessions revoked, or `None` if the command was carried
    /// out before, and changes nothing then. A server that holds no link
    /// session is refused as [`Error::NotFound`].
    pub fn unlink_satellite(&self, peer: Id, command: Command) -> Result<Option<Vec<Id>>, Error> {
        self.transact(move |transaction, now_ms, _| {
            if receipt(transaction, &command)?.is_some() {
                return Ok(None);
            }
            let revoked = revoke(
                transaction,
                now_ms,
                "peer_server_uuid = ?2",
                &[peer.as_bytes()],
            )?;
            if revoked.is_empty() {
                return Err(Error::NotFound("a link session of that server"));
            }
            transaction.execute(
                "DELETE FROM server_setting WHERE key = 'player.' || hex(?1)",
                [peer.as_bytes()],
            )?;
            record_receipt(transaction, &command, UNLINK_METHOD, CARRIED_OUT, now_ms)?;
            Ok(Some(revoked))
        })
    }

    /// Names the link session of the satellite `peer` `label`, and says
    /// whether that was a new name. The same name again is only read.
    pub fn relabel_link_session(&self, peer: Id, label: &str) -> Result<bool, Error> {
        let label = label.to_owned();
        let named = self
            .link_sessions()?
            .into_iter()
            .any(|session| session.peer == peer && session.label == label);
        if named {
            return Ok(false);
        }
        self.transact(move |transaction, _, _| {
            let changed = transaction.execute(
                "UPDATE session SET label = ?1
                 WHERE peer_server_uuid = ?2 AND revoked_at_ms IS NULL AND label != ?1",
                (&label, peer.as_bytes()),
            )?;
            Ok(changed > 0)
        })
    }

    /// Remembers player membership between runs. The live socket and its state
    /// belong to this run alone.
    pub fn set_peer_player(&self, peer: Id, present: bool) -> Result<(), Error> {
        self.transact(move |tx, _, _| {
            if present {
                tx.execute(
                    "INSERT OR IGNORE INTO server_setting(key, value_json)
                            VALUES ('player.' || hex(?1), 'true')",
                    [peer.as_bytes()],
                )?;
            } else {
                tx.execute(
                    "DELETE FROM server_setting WHERE key = 'player.' || hex(?1)",
                    [peer.as_bytes()],
                )?;
            }
            Ok(())
        })
    }

    /// The link sessions that have not been revoked, oldest first. A
    /// satellite holds one, and more while it replaces its token or joins
    /// again.
    pub fn link_sessions(&self) -> Result<Vec<LinkSession>, Error> {
        self.read(|connection| {
            let rows = LinkSessionRow::query_all(
                connection,
                "FROM session
                 WHERE peer_server_uuid IS NOT NULL AND revoked_at_ms IS NULL
                 ORDER BY id",
                [],
            )?;
            let mut sessions = Vec::with_capacity(rows.len());
            for row in rows {
                let session = Id::from_bytes(row.public_uuid);
                // The role only names the permissions, which are kept beside
                // it: one this server does not know is read as none, and
                // costs the satellite nothing of its link.
                let unknown = |_: &Error| tracing::warn!(%session, "a stored role is unknown");
                let role = row
                    .role
                    .as_deref()
                    .and_then(|name| known_role(name).inspect_err(unknown).ok());
                let permissions = permissions_from_json(&row.permissions_json)?;
                sessions.push(LinkSession {
                    session,
                    peer: Id::from_bytes(row.peer_server_uuid),
                    label: row.label,
                    token_hash: row.secret_token_hash,
                    created_at_ms: row.created_at_ms,
                    public_key: row.peer_public_key,
                    role,
                    permissions,
                    has_player: row.has_player,
                });
            }
            Ok(sessions)
        })
    }
}

/// A stored role, refused if this server does not know it: only this server
/// writes one, and a role it does not know grants nothing.
fn known_role(name: &str) -> Result<TokenRole, Error> {
    let role = TokenRole::parse(name);
    if !role.is_known() {
        return Err(Error::Corrupt(
            "a stored token role is one this server does not know",
        ));
    }
    Ok(role)
}

/// What a library write that registers a satellite is recorded as.
pub const REGISTER_METHOD: &str = "link.register";

impl LibraryStore {
    /// The name the library's registry gives the server `server`, if it
    /// has it.
    pub fn server_name(&self, server: Id) -> Result<Option<String>, Error> {
        self.read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT name FROM server WHERE public_uuid = ?1",
                    [server.as_bytes()],
                    sql_row::scalar,
                )
                .optional()?)
        })
    }

    /// Adds the server `server` to the library's registry, with its player
    /// as a place listens come from, so that what it plays can be taken
    /// in. A server already there keeps its rows and takes the new name.
    /// `client` is the session it said its name through, if it has one yet.
    pub fn register_server(
        &self,
        server: Id,
        name: &str,
        client: Option<Client>,
    ) -> Result<(), Error> {
        let name = name.to_owned();
        self.write(
            WriteRequest {
                method: REGISTER_METHOD,
                command: None,
                client,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                let (connection, rev) = (write.connection(), write.rev());
                connection.execute(
                    "INSERT INTO server (public_uuid, name, created_at_ms, rev)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (public_uuid) DO UPDATE
                       SET name = excluded.name, rev = excluded.rev",
                    (server.as_bytes(), &name, write.now_ms(), rev),
                )?;
                let row: i64 = connection.query_row(
                    "SELECT id FROM server WHERE public_uuid = ?1",
                    [server.as_bytes()],
                    sql_row::scalar,
                )?;
                let has_player: bool = connection.query_row(
                    "SELECT EXISTS (SELECT 1 FROM history_endpoint WHERE kind = 'player'
                      AND player_uuid = ?1)",
                    [server.as_bytes()],
                    sql_row::scalar,
                )?;
                if !has_player {
                    add_player_endpoint(write, row, server, OWN_PLAYER)?;
                }
                Ok(String::new())
            },
        )?;
        Ok(())
    }
}

/// What marks a listen staged here as one for the library it was heard from,
/// by the listen's ID in hex: while this server is not linked to that
/// library, it waits. One with no mark is for the library there is.
pub const LISTEN_LIBRARY: &str = "outbox.library.";

/// Marks each listen staged and not marked yet as one for `library`.
fn mark_listens_of(transaction: &Transaction<'_>, library: Id) -> Result<(), Error> {
    transaction.execute(
        "INSERT INTO server_setting (key, value_json)
         SELECT ?1 || hex(observation_uuid), json_quote(?2) FROM observation_outbox WHERE true
         ON CONFLICT (key) DO NOTHING",
        (LISTEN_LIBRARY, library.to_string()),
    )?;
    Ok(())
}

/// Marks the listen `listen`, if it is not marked yet, as one for `library`.
pub fn mark_listen(transaction: &Transaction<'_>, listen: Id, library: Id) -> Result<(), Error> {
    transaction.execute(
        "INSERT INTO server_setting (key, value_json) VALUES (?1 || hex(?2), json_quote(?3))
         ON CONFLICT (key) DO NOTHING",
        (LISTEN_LIBRARY, listen.as_bytes(), library.to_string()),
    )?;
    Ok(())
}

/// Revokes the sessions that `which` picks and that are not revoked yet,
/// and returns their public IDs. `which` is this module's own SQL, whose
/// parameters `params` begin at `?2`.
fn revoke(
    transaction: &Transaction<'_>,
    now_ms: i64,
    which: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<Id>, Error> {
    let mut statement = transaction.prepare(&format!(
        "UPDATE session SET revoked_at_ms = ?1
         WHERE revoked_at_ms IS NULL AND {which} RETURNING public_uuid"
    ))?;
    let mut all: Vec<&dyn rusqlite::ToSql> = vec![&now_ms];
    all.extend(params);
    let revoked = statement
        .query_map(all.as_slice(), |row| {
            Ok(Id::from_bytes(sql_row::scalar::<[u8; 16]>(row)?))
        })?
        .collect::<Result<_, _>>()?;
    Ok(revoked)
}

fn read_hub_link(connection: &Connection) -> Result<Option<HubLink>, Error> {
    let row = HubLinkRow::query_optional(connection, "FROM hub_link WHERE id = 1", [])?;
    row.map(|row| {
        Ok(HubLink {
            hub: Id::from_bytes(row.hub_server_uuid),
            hub_public_key: row.hub_public_key,
            hub_name: row.hub_name,
            library_id: Id::from_bytes(row.library_uuid),
            hub_epoch: row.hub_epoch,
            routes: serde_json::from_str(&row.routes_json)?,
            token: SessionToken::new(row.secret_token),
            linked_at_ms: row.linked_at_ms,
        })
    })
    .transpose()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::testing::{CountingEntropy, FixedClock};
    use crate::{Fingerprint, Role, ServerStore};
    use ritornel_contract::Permission;

    fn store() -> ServerStore {
        let store = ServerStore::open_in_memory(
            Arc::new(FixedClock::at(1_000)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        store.ensure_identity("desk").unwrap();
        store
    }

    fn link() -> HubLink {
        HubLink {
            hub: Id::from_bytes([0x11; 16]),
            hub_public_key: [0x22; 32],
            hub_name: "attic".to_owned(),
            library_id: Id::from_bytes([0x33; 16]),
            hub_epoch: 6,
            routes: vec![
                "192.168.1.20:4747".to_owned(),
                "100.101.7.3:4747".to_owned(),
            ],
            token: SessionToken::new("a".repeat(64)),
            linked_at_ms: 1_000,
        }
    }

    fn command(id: u8) -> Command {
        Command {
            id: Id::from_bytes([id; 16]),
            fingerprint: Fingerprint::of("link.test", &[]),
        }
    }

    #[test]
    fn joining_makes_a_server_a_satellite_of_one_hub() {
        let store = store();
        assert!(store.hub_link().unwrap().is_none());
        let identity = store.link_to_hub(&link(), command(1)).unwrap().unwrap();
        assert_eq!(identity.role, Role::Satellite);
        assert_eq!(identity.library_id, Some(link().library_id));
        let kept = store.hub_link().unwrap().unwrap();
        let expected = link();
        assert_eq!(
            (
                kept.hub,
                kept.hub_public_key,
                kept.hub_name,
                kept.library_id
            ),
            (
                expected.hub,
                expected.hub_public_key,
                expected.hub_name,
                expected.library_id
            )
        );
        assert_eq!(
            (kept.hub_epoch, kept.routes),
            (expected.hub_epoch, expected.routes)
        );
        assert_eq!(kept.token.expose(), expected.token.expose());
        assert!(store.stored_result(command(1)).unwrap().is_some());

        // Joined again, the same hub and library under the same key: what
        // may differ is replaced.
        let again = HubLink {
            hub_name: "loft".to_owned(),
            hub_epoch: 7,
            routes: vec!["10.0.0.2:4747".to_owned()],
            token: SessionToken::new("b".repeat(64)),
            linked_at_ms: 2_000,
            ..link()
        };
        let identity = store.link_to_hub(&again, command(2)).unwrap().unwrap();
        assert_eq!(identity.role, Role::Satellite);
        let kept = store.hub_link().unwrap().unwrap();
        assert_eq!(
            (kept.hub_name, kept.hub_epoch, kept.routes),
            (again.hub_name, again.hub_epoch, again.routes)
        );
        assert_eq!(
            (kept.token.expose(), kept.linked_at_ms),
            (again.token.expose(), 2_000)
        );

        // The first command again changes nothing, and its key is not taken
        // for another.
        assert!(store.link_to_hub(&link(), command(1)).unwrap().is_none());
        let reused = Command {
            fingerprint: Fingerprint::of("link.other", &[]),
            ..command(1)
        };
        assert!(matches!(
            store.link_to_hub(&link(), reused),
            Err(Error::CommandMismatch { .. })
        ));

        // Another hub, another library or another key is refused, and
        // changes nothing.
        for (at, other) in [
            HubLink {
                hub: Id::from_bytes([9; 16]),
                ..link()
            },
            HubLink {
                library_id: Id::from_bytes([9; 16]),
                ..link()
            },
            HubLink {
                hub_public_key: [9; 32],
                ..link()
            },
        ]
        .into_iter()
        .enumerate()
        {
            let command = command(10 + u8::try_from(at).unwrap());
            assert!(matches!(
                store.link_to_hub(&other, command),
                Err(Error::Invalid(_))
            ));
            assert!(store.stored_result(command).unwrap().is_none());
        }
        assert_eq!(
            store.hub_link().unwrap().unwrap().token.expose(),
            again.token.expose()
        );
    }

    #[test]
    fn a_hub_does_not_join_another() {
        let store = store();
        store.claim_library(Id::from_bytes([0x44; 16])).unwrap();
        assert!(matches!(
            store.link_to_hub(&link(), command(1)),
            Err(Error::Invalid(_))
        ));
        assert!(store.hub_link().unwrap().is_none());
        // Nor has it a link to end.
        assert!(matches!(
            store.unlink_from_hub(command(2)),
            Err(Error::NotFound(_))
        ));
        assert_eq!(store.identity().unwrap().unwrap().role, Role::Hub);
    }

    #[test]
    fn unlinking_a_satellite_is_carried_out_once_and_lets_it_join_any_hub() {
        let store = store();
        assert!(matches!(
            store.unlink_from_hub(command(1)),
            Err(Error::NotFound(_))
        ));
        store.link_to_hub(&link(), command(2)).unwrap();
        let player = store.identity().unwrap().unwrap().server_id;
        store
            .transact(move |tx, now_ms, _| {
                tx.execute(
                    "INSERT INTO playback_session (player_uuid, listener_uuid, updated_at_ms)
                     VALUES (?1, ?2, ?3)",
                    (player.as_bytes(), [0x66_u8; 16], now_ms),
                )?;
                Ok(())
            })
            .unwrap();
        let identity = store.unlink_from_hub(command(3)).unwrap().unwrap();
        assert_eq!(
            (identity.role, identity.library_id),
            (Role::Unassigned, None)
        );
        assert!(store.hub_link().unwrap().is_none());
        let listener: Option<[u8; 16]> = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT listener_uuid FROM playback_session WHERE player_uuid = ?1",
                    [player.as_bytes()],
                    sql_row::scalar,
                )?)
            })
            .unwrap();
        assert_eq!(listener, None);

        let other = HubLink {
            hub: Id::from_bytes([9; 16]),
            library_id: Id::from_bytes([8; 16]),
            ..link()
        };
        store.link_to_hub(&other, command(4)).unwrap();
        // The command again does not end the link made since.
        assert!(store.unlink_from_hub(command(3)).unwrap().is_none());
        assert_eq!(store.hub_link().unwrap().unwrap().hub, other.hub);
    }

    #[test]
    fn a_links_token_is_replaced_only_where_it_is_the_one_expected() {
        let store = store();
        store.link_to_hub(&link(), command(1)).unwrap();
        let (held, new) = (link().token, SessionToken::new("c".repeat(64)));
        let replace = |from, to, id| store.replace_link_token(from, to, command(id));
        assert_eq!(replace(&new, &held, 2).unwrap(), Some(false));
        assert!(store.stored_result(command(2)).unwrap().is_none());
        assert_eq!(replace(&held, &new, 3).unwrap(), Some(true));
        assert!(store.stored_result(command(3)).unwrap().is_some());
        // The command again, though it names the token there is now.
        assert_eq!(replace(&new, &held, 3).unwrap(), None);
        let kept = store.hub_link().unwrap().unwrap();
        assert_eq!(kept.token.expose(), new.expose());
        // Nothing else of the link changed.
        assert!(kept.is_of(&link()));
        assert_eq!(kept.linked_at_ms, link().linked_at_ms);
    }

    /// Issues `peer` a session, as joining does.
    fn joined(store: &ServerStore, peer: Id) -> Id {
        let satellite = PermissionSet::for_role(&TokenRole::Satellite);
        store
            .issue_link_session(peer, [7; 32], "desk", Some(TokenRole::Satellite), satellite)
            .unwrap()
            .0
    }

    /// Renews `current`, as the attempt `attempt`.
    fn renewed(store: &ServerStore, current: Id, attempt: u8) -> (Id, SessionToken) {
        store
            .renew_link_session(current, command(attempt))
            .unwrap()
            .unwrap()
    }

    fn active(store: &ServerStore) -> Vec<Id> {
        let sessions = store.link_sessions().unwrap();
        sessions.iter().map(|held| held.session).collect()
    }

    /// A link session is stored as `satellite`, and `server.db` refuses
    /// the role's name from before contract 18.
    #[test]
    fn link_session_role_is_satellite_and_player_is_refused() {
        let store = store();
        let session = joined(&store, Id::from_bytes([0x55; 16]));
        let role: Option<String> = store
            .read(move |connection| {
                let sql = "SELECT role FROM session WHERE public_uuid = ?1";
                Ok(connection.query_row(sql, [session.as_bytes()], sql_row::scalar)?)
            })
            .unwrap();
        assert_eq!(role, Some("satellite".to_owned()));
        assert_eq!(
            store.link_sessions().unwrap()[0].role,
            Some(TokenRole::Satellite)
        );
        let refused = store.transact(move |transaction, _, _| {
            let sql = "UPDATE session SET role = 'player' WHERE public_uuid = ?1";
            Ok(transaction.execute(sql, [session.as_bytes()])?)
        });
        assert!(refused.is_err(), "server.db stored a `player` role");
    }

    /// A role this server does not know is never written or carried on to
    /// a renewed session, and one found stored is read as none.
    #[test]
    fn unknown_role_is_never_written_or_renewed_and_read_as_none() {
        let store = store();
        let satellite = PermissionSet::for_role(&TokenRole::Satellite);
        let curator = Some(TokenRole::parse("curator"));
        let peer = Id::from_bytes([0x57; 16]);
        let refused = store.issue_link_session(peer, [7; 32], "desk", curator, satellite);
        assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
        assert!(store.link_sessions().unwrap().is_empty());

        let session = joined(&store, Id::from_bytes([0x55; 16]));
        store
            .transact(move |transaction, _, _| {
                transaction.pragma_update(None, "ignore_check_constraints", true)?;
                let sql = "UPDATE session SET role = 'curator' WHERE public_uuid = ?1";
                transaction.execute(sql, [session.as_bytes()])?;
                transaction.pragma_update(None, "ignore_check_constraints", false)?;
                Ok(())
            })
            .unwrap();
        let read = store.link_sessions().unwrap();
        assert_eq!(
            read.iter()
                .map(|held| (held.session, &held.role))
                .collect::<Vec<_>>(),
            [(session, &None)]
        );
        let renewed = store.renew_link_session(session, command(1));
        assert!(matches!(renewed, Err(Error::Corrupt(_))), "{renewed:?}");
    }

    #[test]
    fn a_renewed_session_is_like_the_old_and_ends_it_once_confirmed() {
        let store = store();
        let peer = Id::from_bytes([0x55; 16]);
        let other = joined(&store, Id::from_bytes([0x56; 16]));
        let old = joined(&store, peer);
        let (new, token) = renewed(&store, old, 1);
        assert_eq!(active(&store), [other, old, new]);
        let sessions = store.link_sessions().unwrap();
        let (held, renewed) = (&sessions[1], &sessions[2]);
        assert_eq!(renewed.token_hash, token.hash());
        assert_ne!(renewed.token_hash, held.token_hash);
        assert_eq!(
            (renewed.peer, renewed.public_key, &renewed.label),
            (held.peer, held.public_key, &held.label)
        );
        assert_eq!(
            (&renewed.role, renewed.permissions),
            (&held.role, held.permissions)
        );

        // The old one used confirms nothing of the new.
        assert!(store.confirm_link_session(old).unwrap().is_empty());
        assert_eq!(active(&store), [other, old, new]);
        assert_eq!(store.confirm_link_session(new).unwrap(), [old]);
        assert_eq!(active(&store), [other, new]);
        // Again, and by the one that ended, changes nothing.
        assert!(store.confirm_link_session(new).unwrap().is_empty());
        assert!(store.confirm_link_session(old).unwrap().is_empty());
        assert!(store.renew_link_session(old, command(2)).unwrap().is_none());
        assert_eq!(active(&store), [other, new]);
        // The local credential is neither renewed nor confirmed.
        let local = store.local_session().unwrap().unwrap();
        assert!(
            store
                .renew_link_session(local, command(3))
                .unwrap()
                .is_none()
        );
        assert!(store.confirm_link_session(local).unwrap().is_empty());
        assert!(!store.revoke_link_session(local).unwrap());
    }

    #[test]
    fn a_renewal_whose_answer_was_lost_ends_once_another_is_confirmed() {
        let store = store();
        let old = joined(&store, Id::from_bytes([0x55; 16]));
        let (lost, _) = renewed(&store, old, 1);
        let (new, _) = renewed(&store, old, 2);
        assert_eq!(active(&store), [old, lost, new]);
        assert_eq!(store.confirm_link_session(new).unwrap(), [old, lost]);
        assert_eq!(active(&store), [new]);
    }

    #[test]
    fn a_renewal_sent_again_issues_nothing_and_ends_nothing() {
        let store = store();
        let old = joined(&store, Id::from_bytes([0x55; 16]));
        let (new, _) = renewed(&store, old, 1);
        for _ in 0..2 {
            assert!(matches!(
                store.renew_link_session(old, command(1)),
                Err(Error::Invalid(_))
            ));
        }
        assert_eq!(active(&store), [old, new]);
    }

    #[test]
    fn joining_again_ends_what_was_issued_before_once_it_is_confirmed() {
        let store = store();
        let peer = Id::from_bytes([0x55; 16]);
        let old = joined(&store, peer);
        let (new, _) = renewed(&store, old, 1);
        let again = joined(&store, peer);
        // Until then each works, so a join that fails costs nothing.
        assert_eq!(active(&store), [old, new, again]);
        assert_eq!(store.confirm_link_session(again).unwrap(), [old, new]);
        assert!(store.confirm_link_session(new).unwrap().is_empty());
        assert_eq!(active(&store), [again]);
    }

    #[test]
    fn a_hub_unlinks_a_satellite_once_and_by_name() {
        let store = store();
        let (peer, other) = (Id::from_bytes([0x55; 16]), Id::from_bytes([0x56; 16]));
        let old = joined(&store, peer);
        let staying = joined(&store, other);
        let (new, _) = renewed(&store, old, 9);
        store.set_peer_player(peer, true).unwrap();
        let revoked = store.unlink_satellite(peer, command(1)).unwrap().unwrap();
        assert_eq!(revoked.len(), 2);
        assert!(revoked.contains(&old) && revoked.contains(&new));
        assert_eq!(active(&store), [staying]);

        // It may be linked again, with the key it proved and no other, and
        // the command again does not end that. It announced no player since.
        assert_eq!(store.peer_public_key(peer).unwrap(), Some([7; 32]));
        let again = joined(&store, peer);
        assert!(store.unlink_satellite(peer, command(1)).unwrap().is_none());
        assert_eq!(active(&store), [staying, again]);
        assert!(!store.link_sessions().unwrap()[1].has_player);

        let unknown = Id::from_bytes([0x57; 16]);
        assert!(matches!(
            store.unlink_satellite(unknown, command(2)),
            Err(Error::NotFound(_))
        ));
        assert!(store.stored_result(command(2)).unwrap().is_none());
        assert!(store.revoke_link_session(again).unwrap());
        assert!(!store.revoke_link_session(again).unwrap());
        assert_eq!(active(&store), [staying]);
    }

    #[test]
    fn unknown_permission_is_never_stored_nor_read_back() {
        let store = store();
        let peer = Id::from_bytes([0x58; 16]);
        let asked = PermissionSet::from_slice(&[
            Permission::LibraryRead,
            Permission::StatusRead,
            Permission::parse("mixes:write"),
        ]);
        let (session, _) = store
            .issue_link_session(peer, [7; 32], "desk", None, asked)
            .unwrap();
        let kept = store.read(move |connection| {
            let sql = "SELECT permissions_json FROM session WHERE public_uuid = ?1";
            let read = connection.query_row(sql, [session.as_bytes()], sql_row::scalar::<String>);
            Ok(read?)
        });
        assert_eq!(kept.unwrap(), r#"["library:read","status:read"]"#);
        store
            .transact(move |transaction, _, _| {
                let sql = r#"UPDATE session SET permissions_json = '["library:read","mixes:write"]'
                             WHERE public_uuid = ?1"#;
                Ok(transaction.execute(sql, [session.as_bytes()])?)
            })
            .unwrap();
        assert!(matches!(store.link_sessions(), Err(Error::Corrupt(_))));
    }

    #[test]
    fn renewal_of_unknown_permission_is_refused() {
        let store = store();
        let current = joined(&store, Id::from_bytes([0x59; 16]));
        store
            .transact(move |transaction, _, _| {
                let sql = r#"UPDATE session SET permissions_json = '["library:read","mixes:write"]'
                             WHERE public_uuid = ?1"#;
                Ok(transaction.execute(sql, [current.as_bytes()])?)
            })
            .unwrap();
        let renewed = store.renew_link_session(current, command(1));
        assert!(matches!(renewed, Err(Error::Corrupt(_))), "{renewed:?}");
        let links = store.read(|connection| {
            let sql = "SELECT count(*) FROM session WHERE peer_server_uuid IS NOT NULL";
            Ok(connection.query_row(sql, [], sql_row::scalar::<i64>)?)
        });
        assert_eq!(links.unwrap(), 1);
        assert!(store.stored_result(command(1)).unwrap().is_none());
    }

    #[test]
    fn a_satellite_holds_one_session_and_only_its_hash_is_kept() {
        let store = store();
        let peer = Id::from_bytes([0x55; 16]);
        let personal = PermissionSet::for_role(&TokenRole::Personal);
        let (first, first_token) = store
            .issue_link_session(peer, [7; 32], "desk", Some(TokenRole::Personal), personal)
            .unwrap();
        let (second, second_token) = store
            .issue_link_session(peer, [7; 32], "desk", Some(TokenRole::Personal), personal)
            .unwrap();
        assert_ne!(first, second);
        assert_ne!(first_token.expose(), second_token.expose());
        assert_eq!(store.confirm_link_session(second).unwrap(), [first]);
        let sessions = store.link_sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        let held = sessions.first().unwrap();
        assert_eq!((held.session, held.peer), (second, peer));
        assert_eq!(held.token_hash, second_token.hash());
        assert_eq!(held.role, Some(TokenRole::Personal));
        assert_eq!(held.permissions, personal);
        assert_eq!(store.peer_public_key(peer).unwrap(), Some([7; 32]));
        // Another key does not take the ID over.
        assert!(matches!(
            store.issue_link_session(peer, [8; 32], "thief", Some(TokenRole::Personal), personal),
            Err(Error::Invalid(_))
        ));
        assert_eq!(store.link_sessions().unwrap().len(), 1);
        // The local credential is not a link session.
        assert!(
            sessions
                .iter()
                .all(|session| Some(session.session) != store.local_session().unwrap())
        );
    }
}
