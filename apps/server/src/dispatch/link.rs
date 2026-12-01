//! `link.invite`, `link.join`, `link.unlink`, `link.rotate` and
//! `link.status`, the hub's side of a satellite joining and of replacing its
//! token (`link.renew` and `link.confirm`), what a hub tells a satellite's
//! player (`link.tracks` and `link.copies`), and the listens it takes from
//! one (`link.listen`).
//! See "Hub and satellites" in docs/internals/linking.md.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError};

use ritornel_contract::methods::{LinkJoin, LinkListen, LinkRenew, LinkRotate, LinkUnlink, Method};
use ritornel_contract::{
    CONTRACT_VERSION, ErrorCode, HubCopy, HubStatus, Id, InviteLink, LinkCopies, LinkCopiesParams,
    LinkGranted, LinkInvite, LinkInviteParams, LinkJoinParams, LinkListenParams, LinkListened,
    LinkPingParams, LinkPinged, LinkRenewParams, LinkRenewed, LinkRequest, LinkRotateParams,
    LinkStatus, LinkTracks, LinkTracksParams, LinkUnlinkParams, ListenTaken, MAX_CLIENT_TEXT,
    RpcError, SatelliteStatus, ServerRole, hex, link_renew_proof, link_request_proof,
};
use ritornel_engine::playback::{Catalog, Copy, Delivered, Destination, deliver_listens_to};
use ritornel_engine::{
    Clock, Command, Fingerprint, HubLink, Ingested, LISTEN_RECORD_VERSION, ListenRecord,
    SendStamps, SessionToken,
};
use tracing::{error, info, warn};

use super::{Core, Stores, failed, fingerprint, lock};
use crate::Error;
use crate::link::{self, INVITE_LIFE, Peer};
use crate::session::{Session, SessionGrant};
use crate::uplink::Uplink;

/// The most tracks one `link.tracks` answers for, so that no answer
/// outgrows a frame.
const MAX_TRACKS_ASKED: usize = 1000;

/// The longest a listen waits before it is tried again against a hub that
/// could not be reached or had a transient error. When the hub begins
/// answering again, [`Core::reschedule_deliveries`] reschedules transient rows
/// at once, so the longer cap avoids hammering a troubled hub without delaying
/// recovery.
const HUB_BACKOFF_MS: i64 = ritornel_engine::playback::MAX_BACKOFF_MS;

/// The largest number a listen from a satellite may hold: about 35,000
/// years in milliseconds, far beyond any clock or track, and far enough
/// below the limit of the record's arithmetic that no sum or difference of
/// two overflows.
const MAX_PLAUSIBLE: u64 = 1 << 50;

/// Whether every number in a listen record is a plausible one.
fn plausible(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Number(number) => number
            .as_i64()
            .map(i64::unsigned_abs)
            .or_else(|| number.as_u64())
            .is_some_and(|number| number <= MAX_PLAUSIBLE),
        serde_json::Value::Array(values) => values.iter().all(plausible),
        serde_json::Value::Object(fields) => fields.values().all(plausible),
        _ => true,
    }
}

/// Where a call is answered on a satellite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Route {
    /// On the satellite: what is its own, such as its player.
    Here,
    /// At the hub, forwarded unchanged: reading and changing the library.
    Hub,
    /// Nowhere: it names folders, services or caches of the hub's machine,
    /// which a satellite does not manage. It is made on the hub.
    Refused(&'static str),
}

/// Where `method` is answered on a satellite: library calls go to the
/// hub; playback, output and pairing are local. `None` for a method no one
/// has placed, which is refused: each new call is placed here on purpose,
/// and a test fails until it is. See "Hub and satellites" in
/// docs/internals/linking.md.
pub(super) fn classify_on_satellite(method: &str) -> Option<Route> {
    const FOLDERS: &str = "the library's folders are on its hub's machine: do this on the hub";
    const TRANSCODES: &str = "manage the transcode cache on the library hub";
    const DEVICE_FOLDERS: &str = "add a folder to sync to on the library hub";
    const LASTFM: &str = "connect or configure Last.fm on the library hub";
    Some(match method {
        // The satellite's own: its session, status, settings, backups,
        // player, queue and link.
        "server.hello"
        | "server.status"
        | "server.logs"
        | "servers.list"
        | "players.list"
        | "events.subscribe"
        | "events.unsubscribe"
        | "media.token"
        | "server.backup"
        | "server.settings"
        | "server.setSettings"
        | "inspect.db"
        | "inspect.table"
        | "inspect.runtime"
        | "playback.get"
        | "playback.setMediaTarget"
        | "playback.play"
        | "playback.pause"
        | "playback.resume"
        | "playback.stop"
        | "playback.seek"
        | "playback.skip"
        | "playback.jump"
        | "playback.set"
        | "queue.window"
        | "queue.add"
        | "queue.remove"
        | "queue.move"
        | "queue.clear"
        | "link.invite"
        | "link.join"
        | "link.unlink"
        | "link.rotate"
        | "link.status"
        | "link.tracks"
        | "link.copies"
        | "link.listen"
        | "link.event"
        | "link.handoff"
        | "link.ping"
        | "link.renew"
        | "link.confirm" => Route::Here,
        // The hub's library: read, changed and scanned there.
        "sources.list"
        | "scan.start"
        | "jobs.list"
        | "jobs.get"
        | "jobs.cancel"
        | "library.stats"
        | "list.open"
        | "list.window"
        | "list.sections"
        | "list.locate"
        | "list.close"
        | "library.search"
        | "album.get"
        | "artist.get"
        | "playback.move"
        | "history.recent"
        | "history.onThisDay"
        | "history.artist"
        | "history.album"
        | "history.artists"
        | "history.albums"
        | "history.track"
        | "history.stream"
        | "history.rebuild"
        | "history.zones"
        | "history.setZones"
        | "tracks.get"
        | "ratings.set"
        | "lastfm.status"
        | "lastfm.sync"
        | "lastfm.report"
        | "imports.stage"
        | "imports.dryRun"
        | "imports.apply"
        | "imports.undo"
        | "imports.get"
        | "imports.list"
        | "library.settings"
        | "library.setSettings"
        | "record.dismiss"
        | "corrections.lookup"
        | "corrections.summary"
        | "corrections.list"
        | "corrections.get"
        | "corrections.preview"
        | "corrections.confirm"
        | "corrections.undo"
        | "corrections.decline"
        | "corrections.keepApart"
        | "corrections.answers"
        | "corrections.answer"
        | "inspect.entity"
        | "inspect.play"
        | "inspect.conflicts"
        | "library.revisions"
        | "devices.list"
        | "devices.get"
        | "devices.formats"
        | "devices.actions"
        | "devices.music"
        | "devices.unmanaged"
        | "devices.plays"
        | "devices.set"
        | "devices.resolve"
        | "devices.sync"
        | "devices.eject"
        | "devices.forget" => Route::Hub,
        "devices.addFolder" => Route::Refused(DEVICE_FOLDERS),
        "transcode.start" | "transcode.prune" => Route::Refused(TRANSCODES),
        "lastfm.signInStart"
        | "lastfm.signInFinish"
        | "lastfm.signOut"
        | "lastfm.setScrobbling" => Route::Refused(LASTFM),
        "library.create"
        | "sources.add"
        | "library.setWatching"
        | "artists.importPictures"
        | "artists.pictureFolders"
        | "sources.tracks"
        | "history.export"
        | "identity.dryRun"
        | "identity.review"
        | "corrections.discs" => Route::Refused(FOLDERS),
        _ => return None,
    })
}

/// Where `method` is answered on a satellite, a method no one has placed
/// being refused ([`classify_on_satellite`]).
pub(super) fn on_a_satellite(method: &str) -> Route {
    classify_on_satellite(method).unwrap_or(Route::Refused(
        "this call is not available through a satellite",
    ))
}

/// Whether a satellite's link session may make the call `method`, with
/// `params`, at its hub: only what the link carries. That is its hello and
/// its subscriptions to what it forwards; what the satellite asks for its
/// player and its listens; what its clients' calls forward
/// ([`Route::Hub`]); and a call for one player, named by its ID, as Play On
/// sends. Everything else is refused, whatever the link's permissions.
pub(super) fn from_a_link(method: &str, params: Option<&serde_json::Value>) -> bool {
    use ritornel_contract::{Topic, TopicsParams};
    match method {
        "server.hello" | "players.list" => true,
        "link.tracks" | "link.copies" | "link.listen" | "link.event" | "link.ping"
        | "link.renew" | "link.confirm" => true,
        "events.subscribe" | "events.unsubscribe" => params
            .and_then(|params| serde_json::from_value::<TopicsParams>(params.clone()).ok())
            .is_some_and(|asked| {
                asked.topics.iter().all(|topic| {
                    crate::uplink::HUB_TOPICS.contains(topic)
                        || (asked.player.is_some()
                            && matches!(topic, Topic::Playback | Topic::Progress | Topic::Queue))
                })
            }),
        _ if super::players::is_player_method(method) => params
            .and_then(|params| params.get("player"))
            .is_some_and(|player| serde_json::from_value::<Id>(player.clone()).is_ok()),
        _ => classify_on_satellite(method) == Some(Route::Hub),
    }
}

/// Why a satellite was refused at `POST /v1/link`: the HTTP status and what
/// it is told.
pub(crate) type Refusal = (u16, String);

fn internal(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(ErrorCode::Internal, error.to_string())
}

const NOT_A_HUB_MESSAGE: &str = "this server is not a library's hub";

fn not_a_hub() -> RpcError {
    RpcError::new(ErrorCode::Invalid, NOT_A_HUB_MESSAGE).with_detail("reason", "not_a_hub")
}

fn stamps_plausible(stamps: SendStamps) -> bool {
    [stamps.sent_at_ms, stamps.sent_mono_ms]
        .iter()
        .all(|stamp| stamp.unsigned_abs() <= MAX_PLAUSIBLE)
}

/// Whether a `link.listen` error from the hub means this specific listen record
/// is permanently unacceptable and retrying it will never succeed. Session or
/// permission errors (`Forbidden`, `Unsupported`, `NotFound`), hub-role errors
/// (`not_a_hub`), and regenerated send-stamp errors remain transient so
/// re-linking or restoring the hub delivers queued listens.
fn is_permanent_listen_rejection(error: &RpcError, stamps: SendStamps) -> bool {
    match error.kind() {
        ErrorCode::IdempotencyMismatch => true,
        ErrorCode::Invalid => {
            let reason = error
                .data
                .details
                .get("reason")
                .and_then(|value| value.as_str());
            if matches!(
                reason,
                Some("not_a_hub" | "bad_send_stamps" | "hello_required")
            ) {
                return false;
            }
            if error.message == NOT_A_HUB_MESSAGE {
                return false;
            }
            // Older hubs on the same contract version return an untagged
            // `Invalid` for both implausible listen records and implausible
            // send timestamps. When the outgoing send stamps were out of range,
            // keep the listen retriable because stamps are regenerated on retry.
            if reason.is_none() && !stamps_plausible(stamps) {
                return false;
            }
            true
        }
        _ => false,
    }
}

fn not_linked() -> RpcError {
    RpcError::new(ErrorCode::Conflict, "this server is linked to no hub")
        .with_detail("reason", "not_linked")
}

fn link_changed() -> RpcError {
    RpcError::new(
        ErrorCode::Conflict,
        "this server's link changed while its token was being replaced",
    )
}

fn revoked() -> RpcError {
    RpcError::new(ErrorCode::Forbidden, "this link session has been revoked")
}

/// Why an attempt to renew a link is refused when it was answered before.
const ATTEMPT_USED: &str = "attempt_used";

fn reason(error: &RpcError) -> Option<&str> {
    error
        .data
        .details
        .get("reason")
        .and_then(|value| value.as_str())
}

/// Revokes the link sessions `unfinished` in `server`, and leaves in it those
/// it could not.
fn revoke_all(unfinished: &mut Vec<Peer>, server: &ritornel_engine::ServerStore) {
    unfinished.retain(|peer| {
        server.revoke_link_session(peer.session).inspect_err(|error| {
            error!(%error, satellite = %peer.server, "a link session that ended could not be revoked in server.db: it is tried again");
        }).is_err()
    });
}

/// Whether the command `command` was carried out before. Its key used before
/// with other params is refused.
fn carried_out(stores: &Stores, command: Command) -> Result<bool, RpcError> {
    stores
        .server
        .stored_result(command)
        .map(|stored| stored.is_some())
        .map_err(|error| failed(Error::Store(error)))
}

/// This server's roots, by name.
fn roots(stores: &Stores) -> Result<HashMap<String, PathBuf>, RpcError> {
    Ok(stores
        .server
        .roots()
        .map_err(internal)?
        .into_iter()
        .map(|(name, path)| (name, PathBuf::from(path)))
        .collect())
}

/// A link call made on a satellite's own link session is refused: a
/// satellite may not invite another server or join one through its hub.
fn not_through_a_link(session: &Session, method: &str) -> Result<(), RpcError> {
    match session.peer() {
        Some(_) => Err(RpcError::new(
            ErrorCode::Forbidden,
            format!("{method} is for a session on this server's own machine, not a satellite's"),
        )),
        None => Ok(()),
    }
}

/// A name from another machine as it is kept and shown: control
/// characters gone, and no longer than a client's name may be.
pub(super) fn untrusted_name(name: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_CLIENT_TEXT)
        .collect();
    match name.trim() {
        "" => "Ritornel server".to_owned(),
        name => name.to_owned(),
    }
}

impl Core {
    /// A satellite said hello as `name`. If it has been renamed since it
    /// joined, as a server named after its computer may be, the hub's
    /// records of it take the new name: its link session, which the hub
    /// lists, and the library's registry of servers.
    ///
    /// Each record is looked at on its own, so a later hello puts right one
    /// that could not be written before, and the name already kept is only
    /// read. Two hellos at once are taken one after the other.
    pub(super) fn satellite_named(&self, stores: &Stores, session: &Session, peer: Id, name: &str) {
        let name = untrusted_name(name);
        // What the hub keeps already is only read, and waits on nothing.
        let labelled = stores.server.link_sessions().is_ok_and(|sessions| {
            sessions
                .iter()
                .any(|session| session.peer == peer && session.label == name)
        });
        let registered = stores
            .library
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_none_or(
                |library| matches!(library.server_name(peer), Ok(Some(known)) if known == name),
            );
        if labelled && registered {
            return;
        }
        let _one_at_a_time = lock(&self.naming);
        let relabelled = stores
            .server
            .relabel_link_session(peer, &name)
            .unwrap_or_else(|error| {
                warn!(%error, satellite = %peer, "a satellite's new name could not be kept");
                false
            });
        let library = stores
            .library
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let registered = library.as_ref().is_some_and(|library| {
            let known = library.server_name(peer);
            if matches!(&known, Ok(Some(known)) if *known == name) {
                return false;
            }
            match known.and_then(|_| library.register_server(peer, &name, session.client())) {
                Ok(()) => true,
                Err(error) => {
                    warn!(%error, satellite = %peer, "a satellite's new name could not be kept in the library");
                    false
                }
            }
        });
        if relabelled || registered {
            self.player_renamed(peer, &name);
            info!(satellite = %peer, %name, "a satellite has a new name");
        }
    }

    /// `link.invite`: a one-time link for a satellite to join with.
    pub(super) fn link_invite(
        &self,
        stores: &Stores,
        session: &Session,
        params: &LinkInviteParams,
    ) -> Result<LinkInvite, RpcError> {
        not_through_a_link(session, "link.invite")?;
        // The role is let go before the library is read: `library.create`
        // takes them the other way round.
        let role = lock(&self.this).role;
        let is_hub = role == ServerRole::Hub
            && stores
                .library
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .is_some();
        if !is_hub {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "only a library's hub invites satellites: create a library here first",
            ));
        }
        let routes = if params.routes.is_empty() {
            self.offered_routes()
        } else {
            // Checked as a satellite will check them, so a link is never
            // made that no satellite would dial.
            link::check_routes(&params.routes)
                .map_err(|why| RpcError::new(ErrorCode::Invalid, why))?;
            params.routes.clone()
        };
        if routes.is_empty() {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "this server listens on loopback only, so no other machine can reach it: start \
                 it with --listen private:<port>",
            )
            .with_detail("reason", "loopback_only"));
        }
        let grant = match (&params.role, &params.permissions) {
            (None, None) => {
                crate::session::SessionGrant::for_role(ritornel_contract::TokenRole::Player)
            }
            (Some(role), None) => crate::session::SessionGrant::for_role(*role),
            (None, Some(perms)) => {
                if perms.is_empty() {
                    return Err(
                        RpcError::new(ErrorCode::Invalid, "permissions cannot be empty")
                            .with_detail("field", "permissions"),
                    );
                }
                let set = ritornel_contract::PermissionSet::from_slice(perms);
                crate::session::SessionGrant::custom(set.matching_role(), set)
            }
            (Some(_), Some(_)) => {
                return Err(RpcError::new(
                    ErrorCode::Invalid,
                    "specify either role or permissions, not both",
                ));
            }
        };
        // A satellite link cannot hold hub-machine administration permissions
        // (folders:manage, server:manage, services:connect, access:manage).
        let link_max =
            ritornel_contract::PermissionSet::for_role(ritornel_contract::TokenRole::Personal);
        if !link_max.is_superset_of(grant.permissions) {
            return Err(RpcError::new(
                ErrorCode::Forbidden,
                "a satellite link cannot hold hub-machine administration permissions",
            ));
        }
        // A satellite link needs library:read (to pull tracks and audio) and
        // status:read (to ping and maintain presence).
        let required = ritornel_contract::PermissionSet::from_slice(&[
            ritornel_contract::Permission::LibraryRead,
            ritornel_contract::Permission::StatusRead,
        ]);
        if !grant.permissions.is_superset_of(required) {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "a satellite link requires library:read and status:read",
            ));
        }
        if !session.permissions().is_superset_of(grant.permissions) {
            return Err(RpcError::new(
                ErrorCode::Forbidden,
                "cannot grant permissions that the calling session does not hold",
            ));
        }
        let secret = self
            .invites
            .issue(&*self.entropy, grant)
            .map_err(internal)?;
        let invite = InviteLink {
            hub: self.server_id,
            key: self.signer.public_key(),
            routes,
            secret,
        };
        // How the routes were found is worth a line: when a satellite
        // cannot reach any of them, this is where to look.
        info!(routes = ?invite.routes, "an invite was made");
        Ok(LinkInvite {
            link: invite.to_string(),
            expires_at_ms: self
                .clock
                .now_ms()
                .saturating_add(i64::try_from(INVITE_LIFE.as_millis()).unwrap_or(i64::MAX)),
        })
    }

    /// Withdraws the open invite whose secret is `secret`, if there is one:
    /// a secret sent where others could read it opens nothing.
    pub(crate) fn withdraw_invite(&self, secret: &[u8]) -> bool {
        self.invites.redeem(secret).is_some()
    }

    /// The hub's side of `POST /v1/link`: checks the secret and the
    /// satellite's version, registers it in the library, and issues its
    /// link session. It writes both databases, so it runs where waiting is
    /// allowed.
    pub(crate) fn grant_link(&self, asked: &LinkRequest) -> Result<LinkGranted, Refusal> {
        let refused = |status: u16, why: &str| (status, format!("{why}\n"));
        if asked.contract_version != CONTRACT_VERSION {
            return Err(refused(
                409,
                &link::versions_differ(CONTRACT_VERSION, asked.contract_version),
            ));
        }
        let secret = hex::decode(&asked.secret).unwrap_or_default();
        // The satellite proves it holds the key it names, for this hub and
        // this invite, before the invite is spent.
        let key = hex::decode_array::<32>(&asked.public_key);
        let proved = key
            .zip(hex::decode_array::<64>(&asked.proof))
            .is_some_and(|(key, proof)| {
                ritornel_engine::verify_signature(
                    &key,
                    &link_request_proof(
                        self.server_id,
                        asked.server_id,
                        asked.contract_version,
                        &secret,
                    ),
                    &proof,
                )
            });
        let (Some(key), true) = (key, proved) else {
            return Err(refused(400, "the satellite did not prove it holds its key"));
        };
        if asked.server_id == self.server_id {
            return Err(refused(409, "a server cannot be its own satellite"));
        }
        let name = untrusted_name(&asked.name);
        let stores = self.stores.read().unwrap_or_else(PoisonError::into_inner);
        let stores = stores
            .as_ref()
            .ok_or_else(|| refused(503, "the server is stopping"))?;
        let library = stores
            .library
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(library) = library.as_ref() else {
            return Err(refused(409, "this server is not a library's hub"));
        };
        let failed = |error: ritornel_engine::Error| {
            warn!(%error, "a satellite could not be linked");
            refused(500, "the hub could not record the link")
        };
        // Serialize key checks, invite redemption, SQLite issuance, and
        // in-memory publication so concurrent joins or re-pairings cannot race.
        let _linking = self.linking(&stores.server);
        // Check peer key conflict before spending the invite or touching the
        // peer registry.
        if stores
            .server
            .peer_public_key(asked.server_id)
            .map_err(failed)?
            .is_some_and(|known| known != key)
        {
            return Err(refused(
                409,
                "a server of this ID is linked already, with another key",
            ));
        }
        let Some(grant) = self.invites.redeem(&secret) else {
            warn!(peer = %asked.server_id, "a satellite offered a secret that is no open invite's");
            return Err(refused(403, "no such invite"));
        };
        // The library first: a satellite registered with no session can
        // join again, and a session with no registry row would deliver
        // listens the library refuses. It has no session to be named by yet.
        library
            .register_server(asked.server_id, &name, None)
            .map_err(failed)?;
        let meta = library.meta().map_err(failed)?;
        let (session, token) = match stores.server.issue_link_session(
            asked.server_id,
            key,
            &name,
            grant.role,
            grant.permissions,
        ) {
            Ok(issued) => issued,
            Err(ritornel_engine::Error::Invalid(why)) => return Err(refused(409, why)),
            Err(error) => return Err(failed(error)),
        };
        // What the satellite held before stays until it uses this one
        // (`link_confirm`), so a join it cannot finish costs it nothing.
        self.link_sessions.add(
            token.hash(),
            Peer {
                server: asked.server_id,
                session,
                grant,
            },
        );
        self.linked_server_called(asked.server_id);
        info!(satellite = %asked.server_id, name = %name, "a satellite joined");
        Ok(LinkGranted {
            token: token.expose().to_owned(),
            library_id: meta.library_id,
            epoch: meta.hub_epoch,
        })
    }

    /// `link.join`: makes this server the satellite of the hub that made
    /// the link. A satellite of that hub already has its link replaced, and
    /// keeps the one it has until the hub has granted another.
    pub(super) fn link_join(
        &self,
        stores: &Stores,
        session: &Session,
        params: &LinkJoinParams,
    ) -> Result<LinkStatus, RpcError> {
        not_through_a_link(session, "link.join")?;
        let command = Command {
            id: params.idempotency_key,
            fingerprint: fingerprint::<LinkJoin>(params)?,
        };
        // Sent again after it joined, and so after the invite was spent.
        if carried_out(stores, command)? {
            return self.link_status(stores);
        }
        let invite = InviteLink::parse(&params.link).ok_or_else(|| {
            RpcError::new(
                ErrorCode::Invalid,
                "that is not a link from `ritornelctl link invite`",
            )
        })?;
        let (changes, before) = {
            let changing = lock(&self.own_link);
            (*changing, stores.server.hub_link().map_err(internal)?)
        };
        match &before {
            None if lock(&self.this).role == ServerRole::Unassigned => {}
            Some(held) if held.hub == invite.hub && held.hub_public_key == invite.key => {}
            Some(held) if held.hub == invite.hub => {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "that link names this server's hub with another key than the one it was \
                     linked with: if the hub is right, unlink this server first",
                )
                .with_detail("reason", "another_key"));
            }
            Some(_) => {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "this server is linked to another hub: unlink it first, with `ritornelctl \
                     link unlink`",
                )
                .with_detail("reason", "another_hub"));
            }
            None => {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "this server already holds a library, and a satellite holds none",
                ));
            }
        }
        link::check_routes(&invite.routes).map_err(|why| RpcError::new(ErrorCode::Invalid, why))?;
        let runtime = self.runtime.as_ref().ok_or_else(|| {
            RpcError::new(
                ErrorCode::Unavailable,
                "this server cannot reach the network",
            )
        })?;
        let name = self.name();
        let (_, address, descriptor) = runtime
            .block_on(async {
                let (candidates, mut tried) = link::candidates(&invite.routes).await;
                let reached = link::first_answer(candidates, |address| {
                    link::reach(address, invite.hub, &invite.key, &*self.entropy)
                })
                .await;
                reached.map_err(|failed| {
                    tried.extend(failed);
                    format!("no route reached the hub. {}", tried.join("; "))
                })
            })
            .map_err(|why| {
                RpcError::new(ErrorCode::Unavailable, why).with_detail("reason", "hub_unreachable")
            })?;
        // The hub answered: if it now refuses, that is its answer, not
        // the network's.
        let granted = runtime
            .block_on(link::request(
                address,
                &invite,
                self.server_id,
                &name,
                &self.signer,
            ))
            .map_err(|why| {
                RpcError::new(ErrorCode::Conflict, why).with_detail("reason", "refused")
            })?;
        let link = HubLink {
            hub: invite.hub,
            hub_public_key: invite.key,
            hub_name: untrusted_name(&descriptor.name),
            library_id: granted.library_id,
            hub_epoch: granted.epoch,
            // Kept as the invite named them: which is best is decided again
            // at each dial (`link::candidates`).
            routes: invite.routes,
            token: SessionToken::new(granted.token),
            linked_at_ms: self.clock.now_ms(),
        };
        {
            let mut changing = lock(&self.own_link);
            // Carried out by another call meanwhile.
            if carried_out(stores, command)? {
                return self.link_status(stores);
            }
            // A link made, replaced or ended while the hub answered is newer
            // than what it granted, though there be none again.
            if *changing != changes {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "this server's link changed while it was joining: join again if it is still \
                     to be",
                )
                .with_detail("reason", "link_changed"));
            }
            let again = before.is_some();
            // Checked again as it is written: the library the hub holds is
            // known only now, and this server may have been unlinked, or
            // linked elsewhere, meanwhile.
            let link_up = || -> Result<bool, RpcError> {
                let Some(identity) =
                    stores
                        .server
                        .link_to_hub(&link, command)
                        .map_err(|error| match error {
                            ritornel_engine::Error::Invalid(_) => RpcError::new(
                                ErrorCode::Conflict,
                                "this server is linked to another hub, or that hub now holds \
                                 another library: unlink it first, with `ritornelctl link unlink`",
                            )
                            .with_detail("reason", "another_library"),
                            error => failed(Error::Store(error)),
                        })?
                else {
                    // Carried out by another call meanwhile.
                    return Ok(false);
                };
                info!(hub = %link.hub, library_id = %link.library_id, %address, again, "linked to a hub");
                lock(&self.this).role = super::role(identity.role);
                Ok(true)
            };
            let linked = if again {
                let linked = link_up()?;
                if linked {
                    self.follow_hub(link.clone(), name, runtime);
                }
                linked
            } else {
                self.take_library(stores, link_up, || {
                    self.follow_hub(link.clone(), name, runtime);
                })?
            };
            if !linked {
                return self.link_status(stores);
            }
            *changing += 1;
            let mut this = lock(&self.this);
            self.changed(&mut this);
        }
        // The hub ends what it issued before, if anything, once the new token
        // is used: this server's presence there does so too, should this fail.
        if let Some(uplink) = self.uplink()
            && let Err(error) = uplink.confirm_token()
        {
            warn!(error = %error.message, "the hub has not yet seen the new link used");
        }
        // Listens that were refused, or waited, go to the hub now.
        if let Err(error) = stores
            .server
            .reschedule_transient_deliveries(self.clock.now_ms())
        {
            warn!(%error, "could not reschedule outbox deliveries after linking");
        }
        self.deliveries.wake();
        self.link_status(stores)
    }

    /// Begins to follow the hub `link` names, in place of the link there was,
    /// if any: each session that follows the hub's events is subscribed on
    /// the new one once the hub answers.
    fn follow_hub(&self, link: HubLink, name: String, runtime: &tokio::runtime::Handle) {
        let uplink = Arc::new(Uplink::new(
            link,
            name,
            runtime.clone(),
            Arc::clone(&self.clock),
            self.bounds.hub_call_wait,
        ));
        let before = {
            let mut held = self.uplink.write().unwrap_or_else(PoisonError::into_inner);
            // A stop that began meanwhile holds this link to its deadline.
            // It is read with the link held, so that of the stop and this
            // join, one sees the other's.
            if let Some(by) = self.hub_stop_by.get() {
                uplink.stop_by(*by);
            }
            held.replace(Arc::clone(&uplink))
        };
        if let Some(before) = before {
            before.end();
            self.masters.let_go_unlinked();
        }
        uplink.reconnect(&self.open_sessions());
    }

    /// `link.unlink`: on a hub, ends a satellite's link; on a satellite, its
    /// own, whether or not its hub answers.
    pub(super) fn link_unlink(
        &self,
        stores: &Stores,
        session: &Session,
        params: &LinkUnlinkParams,
    ) -> Result<LinkStatus, RpcError> {
        not_through_a_link(session, "link.unlink")?;
        let command = Command {
            id: params.idempotency_key,
            fingerprint: fingerprint::<LinkUnlink>(params)?,
        };
        // The receipt and the role are read with the link held still, so that
        // the command sent twice at once is carried out once and answered
        // twice.
        let mut changing = lock(&self.own_link);
        if !carried_out(stores, command)? {
            let role = lock(&self.this).role;
            if role == ServerRole::Satellite {
                self.leave_hub(stores, params.server_id, command)?;
                *changing += 1;
            } else if let Some(satellite) = params.server_id {
                self.unlink_satellite(stores, satellite, command)?;
            } else if role == ServerRole::Hub {
                return Err(
                    RpcError::new(ErrorCode::Invalid, "name the satellite to unlink")
                        .with_detail("field", "serverId"),
                );
            } else {
                return Err(not_linked());
            }
        }
        drop(changing);
        self.link_status(stores)
    }

    /// On a satellite, ends its link to its hub, which is `named` if one is,
    /// with `own_link` held.
    fn leave_hub(
        &self,
        stores: &Stores,
        named: Option<Id>,
        command: Command,
    ) -> Result<(), RpcError> {
        let Some(held) = stores.server.hub_link().map_err(internal)? else {
            return Err(not_linked());
        };
        if named.is_some_and(|named| named != held.hub) {
            return Err(RpcError::new(
                ErrorCode::NotFound,
                "this server is not linked to that one",
            ));
        }
        // The player lets go of the hub's library before the link is removed,
        // so that each listen it was recording is marked as that library's
        // with the rest.
        let left = self.leave_library(stores, held.library_id, || {
            let Some(identity) = stores
                .server
                .unlink_from_hub(command)
                .map_err(|error| failed(Error::Store(error)))?
            else {
                // Carried out by another call meanwhile.
                return Ok(None);
            };
            lock(&self.this).role = super::role(identity.role);
            Ok(self
                .uplink
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .take())
        })?;
        let Some(uplink) = left else { return Ok(()) };
        info!(hub = %uplink.hub(), "this server is no longer linked to its hub");
        uplink.end();
        #[cfg(feature = "media-session")]
        self.media_left_hub();
        self.forget_hub_library();
        self.hub_changed();
        Ok(())
    }

    /// On a hub, ends the link of `satellite`.
    fn unlink_satellite(
        &self,
        stores: &Stores,
        satellite: Id,
        command: Command,
    ) -> Result<(), RpcError> {
        {
            let _linking = self.linking(&stores.server);
            match stores.server.unlink_satellite(satellite, command) {
                Ok(Some(_)) => {}
                Ok(None) => return Ok(()),
                Err(ritornel_engine::Error::NotFound(_)) => {
                    return Err(RpcError::new(
                        ErrorCode::NotFound,
                        "no such satellite is linked to this server",
                    ));
                }
                Err(error) => return Err(failed(Error::Store(error))),
            }
            let ended = self.link_sessions.end(|peer| peer.server == satellite);
            self.close_linked(&ended);
        }
        info!(%satellite, "a satellite was unlinked");
        self.satellite_unlinked(stores, satellite);
        Ok(())
    }

    /// Forgets what this hub keeps of a satellite only while it is linked.
    fn satellite_unlinked(&self, stores: &Stores, satellite: Id) {
        self.player_unlinked(stores, satellite);
        let now = self.clock.now_ms();
        let mut awake = lock(&self.awake);
        awake.activity.forget(satellite);
        awake.follow_the_rule(now);
    }

    /// Ends the link sessions `revoked`, which `server.db` has revoked: their
    /// tokens open nothing, and what they have open closes.
    fn end_link_sessions(&self, revoked: &[Id]) {
        let ended = self
            .link_sessions
            .end(|peer| revoked.contains(&peer.session));
        self.close_linked(&ended);
    }

    /// The token of the link session `peer` came over plain HTTP, where
    /// anyone between could read it: the session is revoked. It writes
    /// `server.db`, so it runs where waiting is allowed.
    pub(crate) fn revoke_exposed(&self, peer: Peer) {
        let stores = self.stores.read().unwrap_or_else(PoisonError::into_inner);
        {
            let mut unfinished = lock(&self.linking);
            // Here first: whatever becomes of the write, the token opens
            // nothing more on this run.
            self.end_link_sessions(&[peer.session]);
            unfinished.push(peer);
            if let Some(stores) = stores.as_ref() {
                revoke_all(&mut unfinished, &stores.server);
            }
        }
        warn!(
            satellite = %peer.server,
            "a satellite's link token came over plain HTTP, where others could read it: its link \
             session is revoked. Update the satellite, if it runs an older release, and join it \
             again with a new invite"
        );
        if let Some(stores) = stores.as_ref()
            && self.link_sessions.of(peer.server) == 0
        {
            self.satellite_unlinked(stores, peer.server);
        }
    }

    /// Holds the link sessions still while they are changed, once what could
    /// not be revoked before has been tried again.
    fn linking(
        &self,
        server: &ritornel_engine::ServerStore,
    ) -> std::sync::MutexGuard<'_, Vec<Peer>> {
        let mut unfinished = lock(&self.linking);
        revoke_all(&mut unfinished, server);
        unfinished
    }

    /// Revokes in `server.db` the sessions ended here that it could not take
    /// before. It waits on the database.
    pub(crate) fn finish_revocations(&self) {
        let stores = self.stores.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(stores) = stores.as_ref() {
            drop(self.linking(&stores.server));
        }
    }

    /// What closes when the link session `session` ends. `None` if it has.
    pub(crate) fn link_session_ended(
        &self,
        session: Id,
    ) -> Option<tokio::sync::watch::Receiver<()>> {
        self.link_sessions.ended(session)
    }

    /// `link.rotate`, on a satellite: asks the hub for another token, keeps
    /// it, and only then has the hub end the one before. A stop at any point
    /// leaves the satellite with a token the hub takes: the old one until the
    /// new is kept, and the new one after, which the hub's next hello
    /// confirms.
    pub(super) fn link_rotate(
        &self,
        stores: &Stores,
        session: &Session,
        params: &LinkRotateParams,
    ) -> Result<LinkStatus, RpcError> {
        not_through_a_link(session, "link.rotate")?;
        let command = Command {
            id: params.idempotency_key,
            fingerprint: fingerprint::<LinkRotate>(params)?,
        };
        let _one_at_a_time = lock(&self.rotating);
        let kept = carried_out(stores, command)?;
        let Some(uplink) = self.uplink() else {
            return if kept {
                self.link_status(stores)
            } else {
                Err(not_linked())
            };
        };
        if !kept {
            self.renew_token(stores, &uplink, command)?;
        }
        if let Err(error) = uplink.confirm_token() {
            if uplink.ended() {
                return Err(link_changed());
            }
            return Err(RpcError::new(
                ErrorCode::Unavailable,
                format!(
                    "this server keeps its new token, and its hub has not yet ended the old one: \
                     it will when it next answers ({})",
                    error.message
                ),
            )
            .with_detail("reason", "rotation_unconfirmed"));
        }
        if !kept {
            info!(hub = %uplink.hub(), "the link's token was replaced");
            // The hub has closed what the old token had open.
            uplink.reconnect(&self.open_sessions());
            uplink.restore();
        }
        self.link_status(stores)
    }

    /// Asks the hub for another token and keeps it, in `server.db` and then in
    /// memory.
    fn renew_token(
        &self,
        stores: &Stores,
        uplink: &Arc<Uplink>,
        command: Command,
    ) -> Result<(), RpcError> {
        let old = uplink.token();
        let ask = || -> Result<LinkRenewed, RpcError> {
            let attempt =
                ritornel_engine::new_id(self.clock.now_ms(), &*self.entropy).map_err(internal)?;
            let proof = self.signer.sign(&link_renew_proof(
                uplink.hub(),
                self.server_id,
                &old.hash(),
                attempt,
            ));
            let asked = LinkRenewParams {
                attempt,
                proof: hex::encode(&proof),
            };
            // Over the link's pinned TLS, which is all an uplink dials.
            let answer = uplink.call(
                LinkRenew::NAME,
                serde_json::to_value(asked).map_err(internal)?,
            )?;
            serde_json::from_value(answer).map_err(internal)
        };
        // A call whose connection is lost is sent again on another, and the
        // hub may have answered it: the token it gave went with the answer.
        let renewed = match ask() {
            Err(error) if reason(&error) == Some(ATTEMPT_USED) => ask()?,
            asked => asked?,
        };
        let new = SessionToken::new(renewed.token);
        let mut changing = lock(&self.own_link);
        if !self.follows(uplink) {
            return Err(link_changed());
        }
        match stores
            .server
            .replace_link_token(&old, &new, command)
            .map_err(|error| failed(Error::Store(error)))?
        {
            Some(true) => {
                *changing += 1;
                uplink.set_token(new);
            }
            Some(false) => return Err(link_changed()),
            // Carried out by another call meanwhile, with its own token.
            None => {}
        }
        Ok(())
    }

    /// `link.renew`, on a hub: another session for the satellite, beside the
    /// one it calls on until it uses the new one. A satellite's session is
    /// taken over TLS alone, so the token travels inside it.
    pub(super) fn link_renew(
        &self,
        stores: &Stores,
        session: &Session,
        params: &LinkRenewParams,
    ) -> Result<LinkRenewed, RpcError> {
        let (Some(peer), Some(current)) = (session.peer(), session.public_id()) else {
            return Err(RpcError::new(
                ErrorCode::Forbidden,
                "link.renew is for a satellite's link session",
            ));
        };
        let _linking = self.linking(&stores.server);
        self.still_linked(peer, current)?;
        let held = stores
            .server
            .link_sessions()
            .map_err(internal)?
            .into_iter()
            .find(|held| held.session == current)
            .ok_or_else(revoked)?;
        // A token alone does not renew itself: whoever read one could
        // otherwise hold the link for good.
        let proved = hex::decode_array::<64>(&params.proof).is_some_and(|proof| {
            ritornel_engine::verify_signature(
                &held.public_key,
                &link_renew_proof(self.server_id, peer, &held.token_hash, params.attempt),
                &proof,
            )
        });
        if !proved {
            return Err(RpcError::new(
                ErrorCode::Forbidden,
                "the satellite did not prove it holds its key",
            ));
        }
        let attempt = Command {
            id: params.attempt,
            fingerprint: Fingerprint::of(LinkRenew::NAME, current.as_bytes()),
        };
        let (session, token) = stores
            .server
            .renew_link_session(current, attempt)
            .map_err(|error| match error {
                ritornel_engine::Error::Invalid(_)
                | ritornel_engine::Error::CommandMismatch { .. } => RpcError::new(
                    ErrorCode::Conflict,
                    "this attempt to renew the link was answered before",
                )
                .with_detail("reason", ATTEMPT_USED),
                error => internal(error),
            })?
            .ok_or_else(revoked)?;
        self.link_sessions.add(
            token.hash(),
            Peer {
                server: peer,
                session,
                grant: SessionGrant::custom(held.role, held.permissions),
            },
        );
        info!(satellite = %peer, "a satellite asked for a new token");
        Ok(LinkRenewed {
            token: token.expose().to_owned(),
        })
    }

    /// Refuses a link session that ended as its call waited its turn.
    fn still_linked(&self, peer: Id, session: Id) -> Result<(), RpcError> {
        if self.link_sessions.is_current(peer, session) {
            Ok(())
        } else {
            Err(revoked())
        }
    }

    /// On a hub, the satellite of this link session has used it, so it keeps
    /// its token: those issued to it before end. It changes nothing for any
    /// other session, and reads only memory while a satellite holds one and nothing is left to
    /// revoke.
    pub(super) fn link_confirm(&self, stores: &Stores, session: &Session) -> Result<(), RpcError> {
        let (Some(peer), Some(used)) = (session.peer(), session.public_id()) else {
            return Ok(());
        };
        let unfinished = self.linking(&stores.server);
        let pending = unfinished.iter().any(|ended| ended.server == peer);
        if self.link_sessions.of(peer) < 2 && !pending {
            return Ok(());
        }
        self.still_linked(peer, used)?;
        if pending {
            return Err(internal(
                "a token of this satellite's that came in the open is not yet revoked",
            ));
        }
        let revoked = stores.server.confirm_link_session(used).map_err(internal)?;
        self.end_link_sessions(&revoked);
        if !revoked.is_empty() {
            info!(satellite = %peer, "a satellite uses its new token, and the one before has ended");
        }
        Ok(())
    }

    /// `link.tracks`, on a hub.
    pub(super) fn link_tracks(
        &self,
        stores: &Stores,
        params: &LinkTracksParams,
    ) -> Result<LinkTracks, RpcError> {
        let library = stores
            .library
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let library = library.as_ref().ok_or_else(not_a_hub)?;
        if params.appearances.len() > MAX_TRACKS_ASKED {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                format!("ask for at most {MAX_TRACKS_ASKED} tracks at a time"),
            ));
        }
        let tracks = library
            .tracks(&params.appearances)
            .map_err(internal)?
            .iter()
            .map(|track| track.as_ref().map(super::playback::track))
            .collect();
        let release = match params.release {
            Some(release) => library
                .release_tracks(release)
                .map_err(internal)?
                .map(|tracks| tracks.iter().map(super::playback::track).collect()),
            None => None,
        };
        Ok(LinkTracks {
            tracks,
            release,
            listener: Catalog::first_listener(library).map_err(internal)?,
        })
    }

    /// `link.copies`, on a hub: the masters it can serve, best first.
    pub(super) fn link_copies(
        &self,
        stores: &Stores,
        params: &LinkCopiesParams,
    ) -> Result<LinkCopies, RpcError> {
        let library = stores
            .library
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let library = library.as_ref().ok_or_else(not_a_hub)?;
        let roots = roots(stores)?;
        let copies = Catalog::copies(library, params.appearance, self.server_id)
            .map_err(internal)?
            .into_iter()
            .filter_map(|copy| {
                let path = copy.path(&roots)?;
                Some(HubCopy {
                    source_item_id: copy.source_item(),
                    revision: copy.revision_no(),
                    asset_id: copy.asset(),
                    duration_ms: copy.duration_ms(),
                    size_bytes: copy.facts().size_bytes,
                    extension: path
                        .extension()
                        .map(|extension| extension.to_string_lossy().to_lowercase())
                        .unwrap_or_default(),
                })
            })
            .collect();
        Ok(LinkCopies { copies })
    }

    /// A master of `appearance`, with this server's roots to open it under,
    /// for `GET /v1/audio`: only one `link.copies` offers, and only at the
    /// revision it offered. Opening it waits on the disk, so it is left to
    /// the caller, once the databases are let go.
    pub(crate) fn master(
        &self,
        appearance: Id,
        source_item: Id,
        revision: i64,
    ) -> Option<(Copy, HashMap<String, PathBuf>)> {
        let stores = self.stores.read().unwrap_or_else(PoisonError::into_inner);
        let stores = stores.as_ref()?;
        let library = stores
            .library
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let library = library.as_ref()?;
        let roots = roots(stores).ok()?;
        let copy = Catalog::copies(library, appearance, self.server_id)
            .ok()?
            .into_iter()
            .find(|copy| copy.source_item() == source_item && copy.revision_no() == revision)?;
        Some((copy, roots))
    }

    /// `link.listen`, on a hub: one listen from a satellite's outbox, taken
    /// in as the hub's own player's are. A satellite reports listens for
    /// its own player only.
    /// `link.ping`: a satellite says it is there and whether it plays.
    pub(super) fn link_ping(
        &self,
        session: &Session,
        params: LinkPingParams,
    ) -> Result<LinkPinged, RpcError> {
        let Some(peer) = session.peer() else {
            return Err(RpcError::new(
                ErrorCode::Forbidden,
                "link.ping is for a satellite's link session",
            ));
        };
        if let Some(summary) = params.player {
            self.player_reported(peer, session, summary)?;
        }
        self.peer_pinged(peer, session, params.audio_problem);
        Ok(LinkPinged {
            kept_awake: self.linked_server_pinged(peer, params.playing),
        })
    }

    pub(super) fn link_listen(
        &self,
        stores: &Stores,
        session: &Session,
        params: LinkListenParams,
    ) -> Result<LinkListened, RpcError> {
        let Some(peer) = session.peer() else {
            return Err(RpcError::new(
                ErrorCode::Forbidden,
                "link.listen is for a satellite's link session",
            ));
        };
        // What another machine sends is checked before the record's
        // arithmetic sees it: no time or count beyond what any clock or
        // track reaches, and a record of the version this hub reads.
        if !plausible(&params.record) {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "that listen holds a number no clock or track reaches",
            ));
        }
        let stamps = [params.sent_at_ms, params.sent_mono_ms];
        if stamps
            .iter()
            .any(|stamp| stamp.unsigned_abs() > MAX_PLAUSIBLE)
        {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "that listen's send timestamp is outside the range any clock reaches",
            )
            .with_detail("reason", "bad_send_stamps"));
        }
        let record: ListenRecord = serde_json::from_value(params.record).map_err(|error| {
            RpcError::new(ErrorCode::Invalid, format!("that is not a listen: {error}"))
        })?;
        if record.v != LISTEN_RECORD_VERSION {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                format!(
                    "that listen is of record version {}, and this hub reads {LISTEN_RECORD_VERSION}",
                    record.v
                ),
            ));
        }
        if record.played_on_server != peer
            || record.played_by() != peer
            || record.listen_id != params.idempotency_key
        {
            return Err(RpcError::new(
                ErrorCode::Forbidden,
                "a satellite reports the listens of its own player, each under its own ID",
            ));
        }
        let library = stores
            .library
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let library = library.as_ref().ok_or_else(not_a_hub)?;
        let ingested = library
            .ingest_listen(
                &record,
                SendStamps {
                    sent_at_ms: params.sent_at_ms,
                    sent_mono_ms: params.sent_mono_ms,
                    sent_boot: params.sent_boot,
                },
                session.client(),
            )
            .map_err(|error| match error {
                // The satellite's to put right, not the hub's.
                ritornel_engine::Error::BadListen(why) => RpcError::new(ErrorCode::Invalid, why),
                other => internal(other),
            })?;
        let taken = match ingested {
            Ingested::Stored(_) => {
                // A play that counts may now be scrobbled, here.
                self.wake_scrobbler();
                ListenTaken::Stored
            }
            Ingested::Duplicate => ListenTaken::Duplicate,
            Ingested::Conflict => {
                warn!(
                    listen_id = %record.listen_id,
                    satellite = %peer,
                    "a satellite sent a listen the record holds otherwise"
                );
                ListenTaken::Conflict
            }
        };
        Ok(LinkListened { taken })
    }

    /// On a satellite, delivers the listens whose turn has come to its hub,
    /// with `link.listen` on the server's own connection, as
    /// [`deliver_listens`](ritornel_engine::playback::deliver_listens)
    /// delivers to a library. `None` on any other server.
    pub(crate) fn deliver_to_hub(
        &self,
        clock: &dyn Clock,
        stamps: &dyn Fn() -> SendStamps,
        after_ingest: &dyn Fn() -> Result<(), ritornel_engine::Error>,
    ) -> Option<Result<Delivered, ritornel_engine::Error>> {
        let uplink = self.uplink()?;
        let library = uplink.library_id();
        let stores = self.stores.read().unwrap_or_else(PoisonError::into_inner);
        let stores = stores.as_ref()?;
        let send = |record: &ListenRecord, stamps: SendStamps| {
            let params = LinkListenParams {
                idempotency_key: record.listen_id,
                record: serde_json::to_value(record)?,
                sent_at_ms: stamps.sent_at_ms,
                sent_mono_ms: stamps.sent_mono_ms,
                sent_boot: stamps.sent_boot,
            };
            let answer = uplink
                .call(LinkListen::NAME, serde_json::to_value(params)?)
                .map_err(|error| {
                    if is_permanent_listen_rejection(&error, stamps) {
                        ritornel_engine::Error::RejectedListen(error.message)
                    } else {
                        ritornel_engine::Error::Playback(error.message)
                    }
                })?;
            let listened: LinkListened = serde_json::from_value(answer)?;
            Ok(match listened.taken {
                // The hub's revision is the hub's: nothing here reads it.
                ListenTaken::Stored => Ingested::Stored(0),
                ListenTaken::Duplicate => Ingested::Duplicate,
                ListenTaken::Conflict => Ingested::Conflict,
            })
        };
        Some(
            deliver_listens_to(
                &stores.server,
                &Destination {
                    library,
                    ingest: &send,
                },
                clock,
                stamps,
                after_ingest,
                HUB_BACKOFF_MS,
                &|| uplink.stopped(),
            )
            .inspect(|done| {
                for (listen, reason) in &done.quarantined {
                    warn!(
                        listen_id = %listen,
                        %reason,
                        "a listen was permanently rejected by the hub and quarantined in the outbox; inspect or discard it with `ritornel-server outbox`"
                    );
                }
            }),
        )
    }

    /// `link.status`.
    pub(super) fn link_status(&self, stores: &Stores) -> Result<LinkStatus, RpcError> {
        let hub = match self.uplink() {
            Some(uplink) => Some(uplink.status()),
            None => stores
                .server
                .hub_link()
                .map_err(internal)?
                .map(|link| HubStatus {
                    server_id: link.hub,
                    name: link.hub_name,
                    library_id: link.library_id,
                    epoch: link.hub_epoch,
                    routes: link.routes,
                    linked_at_ms: link.linked_at_ms,
                    answers: None,
                    since_ms: None,
                    route: None,
                    problem: None,
                }),
        };
        let mut listed = std::collections::HashSet::new();
        let satellites = stores
            .server
            .link_sessions()
            .map_err(internal)?
            .into_iter()
            // One that ended here is not listed, whether or not `server.db` has
            // taken it. A satellite that is replacing its token, or joining
            // again, holds more than one, and is listed with the first.
            .filter(|session| self.link_sessions.is_current(session.peer, session.session))
            .filter(|session| listed.insert(session.peer))
            .map(|session| {
                let health = self.peer_health(session.peer);
                SatelliteStatus {
                    server_id: session.peer,
                    name: session.label,
                    linked_at_ms: session.created_at_ms,
                    permissions: session.permissions.to_vec(),
                    token_role: session.permissions.exact_role(session.role),
                    reachable: health.reachable,
                    last_seen_at_ms: health.last_seen_at_ms,
                    version: health.version,
                    audio_problem: health.audio_problem,
                }
            })
            .collect();
        let (awake, kept_awake) = self.awake();
        Ok(LinkStatus {
            role: lock(&self.this).role,
            hub,
            satellites,
            awake,
            kept_awake,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_method_is_placed_on_a_satellite() {
        for row in ritornel_contract::methods::METHODS {
            assert!(
                classify_on_satellite(row.name).is_some(),
                "{} has no place on a satellite: say whether it is answered there, at the hub, \
                 or not at all",
                row.name
            );
        }
        assert_eq!(classify_on_satellite("library.wipe"), None);
        assert!(matches!(on_a_satellite("library.wipe"), Route::Refused(_)));
    }

    #[test]
    fn a_link_carries_what_a_satellite_sends() {
        let player = json!({ "player": Id::from_bytes([7; 16]) });
        for (method, params) in [
            ("server.hello", json!({})),
            ("players.list", json!({})),
            ("link.tracks", json!({})),
            ("link.copies", json!({})),
            ("link.listen", json!({})),
            ("link.event", json!({})),
            ("link.ping", json!({})),
            ("link.renew", json!({})),
            ("link.confirm", json!({})),
            ("list.open", json!({})),
            ("ratings.set", json!({})),
            ("imports.stage", json!({})),
            ("jobs.cancel", json!({})),
            ("playback.move", json!({})),
            ("playback.pause", player.clone()),
            ("queue.add", player.clone()),
            (
                "events.subscribe",
                json!({ "topics": ["library", "jobs", "players", "list"] }),
            ),
            (
                "events.subscribe",
                json!({ "player": Id::from_bytes([7; 16]), "topics": ["playback", "progress", "queue"] }),
            ),
            ("events.unsubscribe", json!({ "topics": ["library"] })),
        ] {
            assert!(from_a_link(method, Some(&params)), "{method} {params}");
        }
    }

    #[test]
    fn a_link_carries_nothing_else() {
        for (method, params) in [
            ("link.invite", json!({})),
            ("link.join", json!({})),
            ("link.unlink", json!({})),
            ("link.rotate", json!({})),
            ("link.status", json!({})),
            // The hub hands a queue off to a satellite, never the other way.
            ("link.handoff", json!({})),
            ("server.status", json!({})),
            ("server.logs", json!({})),
            ("server.settings", json!({})),
            ("server.setSettings", json!({})),
            ("server.backup", json!({})),
            ("servers.list", json!({})),
            ("media.token", json!({})),
            ("inspect.db", json!({})),
            ("inspect.table", json!({})),
            ("inspect.runtime", json!({})),
            ("transcode.start", json!({})),
            ("lastfm.signInStart", json!({})),
            ("sources.add", json!({})),
            ("devices.addFolder", json!({})),
            ("library.wipe", json!({})),
            // The hub's own player is reached only by naming it.
            ("playback.pause", json!({})),
            ("playback.pause", json!({ "player": null })),
            ("queue.clear", json!({ "player": "not an ID" })),
            ("events.subscribe", json!({ "topics": ["servers"] })),
            ("events.subscribe", json!({ "topics": ["playback"] })),
            ("events.subscribe", json!({})),
        ] {
            assert!(!from_a_link(method, Some(&params)), "{method} {params}");
        }
        assert!(!from_a_link("playback.pause", None));
    }

    #[test]
    fn a_name_from_another_machine_is_kept_short_and_plain() {
        assert_eq!(untrusted_name("  desk\u{7}\n"), "desk");
        assert_eq!(untrusted_name("\u{1b}"), "Ritornel server");
        assert_eq!(untrusted_name(&"x".repeat(500)).len(), MAX_CLIENT_TEXT);
    }

    #[test]
    fn permanent_listen_rejection_only_quarantines_listen_specific_errors() {
        let good_stamps = SendStamps {
            sent_at_ms: 1_794_776_400_000,
            sent_mono_ms: 5_000,
            sent_boot: Id::from_bytes([1; 16]),
        };
        let bad_stamps = SendStamps {
            sent_at_ms: i64::try_from(MAX_PLAUSIBLE).unwrap() + 1,
            sent_mono_ms: 5_000,
            sent_boot: Id::from_bytes([1; 16]),
        };
        // Permanent listen rejections:
        assert!(is_permanent_listen_rejection(
            &RpcError::new(ErrorCode::IdempotencyMismatch, "idempotency mismatch"),
            good_stamps,
        ));
        assert!(is_permanent_listen_rejection(
            &RpcError::new(ErrorCode::Invalid, "unknown listener"),
            good_stamps,
        ));
        assert!(is_permanent_listen_rejection(
            &RpcError::new(ErrorCode::Invalid, "that is not a listen: missing field"),
            good_stamps,
        ));

        // Legacy untagged `Invalid` from an older hub when outgoing send stamps
        // were implausible stays retriable (regenerated on retry).
        assert!(!is_permanent_listen_rejection(
            &RpcError::new(
                ErrorCode::Invalid,
                "that listen holds a number no clock or track reaches",
            ),
            bad_stamps,
        ));

        // Transient / non-listen errors must stay retriable:
        for error in [
            not_a_hub(),
            RpcError::new(ErrorCode::Invalid, NOT_A_HUB_MESSAGE),
            RpcError::new(ErrorCode::Invalid, "bad stamps")
                .with_detail("reason", "bad_send_stamps"),
            RpcError::new(ErrorCode::Invalid, "say hello first")
                .with_detail("reason", "hello_required"),
            RpcError::new(ErrorCode::Forbidden, "revoked or wrong role"),
            RpcError::new(ErrorCode::Unsupported, "contract mismatch"),
            RpcError::new(ErrorCode::NotFound, "method not found"),
            RpcError::new(ErrorCode::Unavailable, "hub unreachable"),
            RpcError::new(ErrorCode::Conflict, "database busy"),
            RpcError::new(ErrorCode::Internal, "transient failure"),
        ] {
            assert!(
                !is_permanent_listen_rejection(&error, good_stamps),
                "should stay transient: {error:?}"
            );
        }
    }
}
