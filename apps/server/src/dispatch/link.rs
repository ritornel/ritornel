//! `link.invite`, `link.manage`, and `link.status`, the hub's side of a
//! satellite joining and of replacing its token (`link.renew` and
//! `link.confirm`), what a hub tells a satellite's player (`link.tracks` and
//! `link.copies`), and the listens it takes from one (`link.observation`).
//! See "Hub and satellites" in docs/internals/linking.md.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError};

use ritornel_contract::methods::{LinkManage, LinkObservation, LinkRenew, Method};
use ritornel_contract::{
    ErrorCode, ErrorReason, HubCopy, HubOnly, HubStatus, Id, InviteLink, LinkCopies,
    LinkCopiesParams, LinkGranted, LinkInvite, LinkInviteParams, LinkManageParams, LinkManaged,
    LinkObservationParams, LinkObserved, LinkPingParams, LinkPinged, LinkRenewParams, LinkRenewed,
    LinkRequest, LinkStatus, LinkTracks, LinkTracksParams, MAX_CLIENT_TEXT, MethodInfo,
    ObservationTaken, Receipt, ReceiptStatus, RpcError, SatelliteStatus, SecretString, SecretUrl,
    ServerRole, hex, link_renew_proof, link_request_proof,
};
use ritornel_engine::{
    Clock, Command, Fingerprint, HubLink, Ingested, LISTEN_RECORD_VERSION, LibraryStore,
    ListenRecord, SendStamps, SessionToken,
};
use ritornel_playback::{
    Catalog, Copy, Delivered, DeliveryOutcome, Destination, deliver_listens_to,
    reschedule_transient_deliveries,
};
use tracing::{error, info, warn};

use super::{Core, Stores, failed, fingerprint, lock};
use crate::Error;
use crate::backup::Backups;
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
const HUB_BACKOFF_MS: i64 = ritornel_playback::MAX_BACKOFF_MS;

/// The largest number a listen from a satellite may hold: about 35,000
/// years in milliseconds, far beyond any clock or track, and far enough
/// below the limit of the record's arithmetic that no sum or difference of
/// two overflows.
const MAX_PLAUSIBLE: u64 = 1 << 50;

/// The library of its own a server would leave behind by joining a hub.
enum LocalLibrary {
    None,
    /// `server.db` and `library.db` both say this server is its hub.
    Hub,
    /// `library.db` names this server as its hub and `server.db` does not:
    /// creating it was cut short between the two.
    Unclaimed,
}

impl LocalLibrary {
    /// Refuses to make this server a satellite while it has one.
    fn refuse_join(self) -> Result<(), RpcError> {
        let why = match self {
            Self::None => return Ok(()),
            Self::Hub => {
                "this server is the hub of its own library. Use a separate data directory to join \
                 another hub"
            }
            Self::Unclaimed => {
                "this server owns library.db, left by an interrupted creation. Restart to finish \
                 it, or use a separate data directory to join another hub"
            }
        };
        Err(RpcError::new(ErrorCode::Conflict, why))
    }
}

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

/// What a satellite says of a call it refuses because it is about
/// something on its hub's machine. Where each call is answered on a
/// satellite is the method table's to say
/// ([`ritornel_contract::OnSatellite`]). See "Hub and
/// satellites" in docs/internals/linking.md.
pub(super) fn on_the_hub(what: HubOnly) -> &'static str {
    match what {
        HubOnly::Folders => "the library's folders are on its hub's machine: do this on the hub",
        HubOnly::Transcodes => "manage the transcode cache on the library hub",
        HubOnly::DeviceFolders => "add a folder to sync to on the library hub",
        HubOnly::Lastfm => "connect or configure Last.fm on the library hub",
    }
}

/// Whether a satellite's link session may make the call `method`, with
/// `params`, at its hub: only what the link carries, derived from the contract
/// method registry (`MethodInfo::link_access`) plus parameter checks for
/// subscription topics and named-player routing. Everything else is refused,
/// whatever the link's permissions.
pub(super) fn from_a_link(method: &MethodInfo, params: Option<&serde_json::Value>) -> bool {
    use ritornel_contract::{Topic, TopicsParams};
    if !method.link_access.allows_satellite_to_hub() {
        return false;
    }
    if matches!(method.name, "events.subscribe" | "events.unsubscribe") {
        return params
            .and_then(|params| serde_json::from_value::<TopicsParams>(params.clone()).ok())
            .is_some_and(|asked| {
                asked.topics.iter().all(|topic| {
                    crate::uplink::HUB_TOPICS.contains(topic)
                        || (asked.player_id.is_some()
                            && matches!(topic, Topic::Playback | Topic::Progress | Topic::Queue))
                })
            });
    }
    if method.player_routed {
        return params
            .and_then(|params| params.get("playerId"))
            .is_some_and(|player| {
                serde_json::from_value::<ritornel_contract::PlayerId>(player.clone()).is_ok()
            });
    }
    true
}

/// Why a satellite was refused at `POST /v1/link`: the HTTP status and what
/// it is told.
pub(crate) type Refusal = (u16, String);

fn internal(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(ErrorCode::Internal, error.to_string())
}

fn not_a_hub() -> RpcError {
    RpcError::new(ErrorCode::Invalid, "this server is not a library's hub")
        .with_reason(ErrorReason::NotAHub)
}

/// What a listen's delivery failed with, from the hub's answer to
/// `link.observation`. Only an answer that the hub will never take this
/// listen, however often it is sent, rejects it, and it is quarantined:
/// `invalid` with the reason `malformed_record`, or `idempotency_mismatch`.
/// Anything else is tried again, since re-linking, a restore or an updated
/// hub may take it: `invalid` with no reason or another, `unsupported` for
/// an unread record version, and a code from a newer hub.
fn listen_refused(error: RpcError) -> ritornel_engine::Error {
    let permanent = match error.known_kind() {
        ErrorCode::IdempotencyMismatch => true,
        ErrorCode::Invalid => error.reason() == Some(ErrorReason::MalformedRecord),
        _ => false,
    };
    if permanent {
        ritornel_engine::Error::RejectedListen(error.message)
    } else {
        ritornel_engine::Error::Playback(error.message)
    }
}

/// What a hub answers a satellite whose listen its library would not take,
/// which [`listen_refused`] reads on the satellite.
fn ingest_refused(error: ritornel_engine::Error) -> RpcError {
    match error {
        // The satellite's to put right, not the hub's, or this hub's once a
        // restore brings back what the listen names: `invalid` with no
        // reason, which the satellite tries again. A hub's own player
        // quarantines it instead (`outbox::is_permanent`), since no other
        // hub will take it.
        ritornel_engine::Error::BadListen(why) => RpcError::new(ErrorCode::Invalid, why),
        // Its ID is already another observation's: no hub ever takes it,
        // and the satellite quarantines it.
        ritornel_engine::Error::CommandMismatch { .. } => RpcError::new(
            ErrorCode::IdempotencyMismatch,
            "that listen's ID is already another observation's",
        ),
        other => internal(other),
    }
}

/// What became of `record` at the hub, from its answer to `link.observation`.
/// Only a receipt for this listen's own command, and done, says the hub holds
/// it: any other answer leaves the listen in the outbox, to be sent again.
fn taken_by_hub(
    record: &ListenRecord,
    listened: LinkObserved,
) -> Result<DeliveryOutcome, ritornel_engine::Error> {
    let receipt = listened.receipt;
    if Id::from(receipt.command_id) != Id::from(record.observation_id)
        || receipt.status != ReceiptStatus::Done
    {
        warn!(
            listen_id = %record.observation_id,
            answered = %receipt.command_id,
            status = ?receipt.status,
            "the hub's receipt is not for this listen, or not done: it is kept and sent again"
        );
        return Err(ritornel_engine::Error::Playback(
            "the hub's receipt does not show it took this listen".to_owned(),
        ));
    }
    // The hub's revision is the hub's: nothing here reads it.
    Ok(match listened.taken {
        ObservationTaken::Stored => DeliveryOutcome::Stored,
        ObservationTaken::Duplicate => DeliveryOutcome::Duplicate,
        ObservationTaken::Conflict => DeliveryOutcome::Conflict,
    })
}

/// The refusal of a listen record of version `v`, which this hub does not
/// read: `unsupported`, later or older, since the satellite keeps the listen
/// and sends it again once this hub, or the satellite itself, is updated and
/// they share a record version.
fn unread_version(v: u64) -> RpcError {
    RpcError::new(
        ErrorCode::Unsupported,
        format!("that listen is of record version {v}, and this hub reads {LISTEN_RECORD_VERSION}"),
    )
}

/// A listen no hub of this contract will take, however often it is sent.
fn malformed(why: impl Into<String>) -> RpcError {
    RpcError::new(ErrorCode::Invalid, why).with_reason(ErrorReason::MalformedRecord)
}

fn not_linked() -> RpcError {
    RpcError::new(ErrorCode::Conflict, "this server is linked to no hub")
        .with_reason(ErrorReason::NotLinked)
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
        // Its name is kept in `server.db` and in `library.db`: a backup
        // waits for both.
        let _both = self.backups().map(Backups::writing_both);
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
            .with_reason(ErrorReason::LoopbackOnly));
        }
        let grant = match (&params.role, &params.permissions) {
            (None, None) => {
                crate::session::SessionGrant::for_role(ritornel_contract::TokenRole::Satellite)
            }
            (Some(role), None) => crate::session::SessionGrant::for_role(role.clone()),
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
            ritornel_contract::PermissionSet::for_role(&ritornel_contract::TokenRole::Personal);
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
            hub: self.server_id.into(),
            key: self.signer.public_key(),
            routes,
            secret,
        };
        // How the routes were found is worth a line: when a satellite
        // cannot reach any of them, this is where to look.
        info!(routes = ?invite.routes, "an invite was made");
        Ok(LinkInvite {
            link: SecretUrl::new(invite.to_string()),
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

    /// The hub's side of a compatible `POST /v1/link`: checks the satellite's
    /// proof before redeeming the invite, registers it in the
    /// library, and issues its link session. It writes both databases, so it
    /// runs where waiting is allowed.
    pub(crate) fn grant_link(&self, asked: &LinkRequest) -> Result<LinkGranted, Refusal> {
        let refused = |status: u16, why: &str| (status, format!("{why}\n"));
        let secret = hex::decode(asked.secret.expose()).unwrap_or_default();
        // The satellite proves it holds the key it names, for this hub, its
        // contract range, and this invite, before the invite is spent.
        let key = hex::decode_array::<32>(&asked.public_key);
        let proved = key
            .zip(hex::decode_array::<64>(&asked.proof))
            .is_some_and(|(key, proof)| {
                ritornel_engine::verify_signature(
                    &key,
                    &link_request_proof(
                        self.server_id,
                        asked.server_id.into(),
                        asked.contract_version,
                        asked.min_contract_version,
                        &secret,
                    ),
                    &proof,
                )
            });
        let (Some(key), true) = (key, proved) else {
            return Err(refused(400, "the satellite did not prove it holds its key"));
        };
        if asked.server_id == self.server_id.into() {
            return Err(refused(409, "a server cannot be its own satellite"));
        }
        let name = untrusted_name(&asked.name);
        let stores = self.stores.read().unwrap_or_else(PoisonError::into_inner);
        let stores = stores
            .as_ref()
            .ok_or_else(|| refused(503, "the server is stopping"))?;
        // The satellite is registered in `library.db` and its session kept
        // in `server.db`: a backup waits for both.
        let _both = self.backups().map(Backups::writing_both);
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
            .peer_public_key(asked.server_id.into())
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
            .register_server(asked.server_id.into(), &name, None)
            .map_err(failed)?;
        let meta = library.meta().map_err(failed)?;
        let (session, token) = match stores.server.issue_link_session(
            asked.server_id.into(),
            key,
            &name,
            grant.role.clone(),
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
                server: asked.server_id.into(),
                session,
                grant,
            },
        );
        self.linked_server_called(asked.server_id.into());
        info!(satellite = %asked.server_id, name = %name, "a satellite joined");
        Ok(LinkGranted {
            token: SecretString::new(token.expose()),
            library_id: meta.library_id.into(),
            epoch: meta.hub_epoch,
        })
    }

    /// `link.manage`: joins a hub, unlinks a satellite or this server, or
    /// rotates this satellite's link token.
    pub(super) fn link_manage(
        &self,
        stores: &Stores,
        session: &Session,
        params: &LinkManageParams,
    ) -> Result<LinkManaged, RpcError> {
        not_through_a_link(session, "link.manage")?;
        let command = Command {
            id: params.command_id().into(),
            fingerprint: fingerprint::<LinkManage>(params)?,
        };
        let status = match params {
            LinkManageParams::Join { link, .. } => {
                self.link_join(stores, command, link.expose())?
            }
            LinkManageParams::Unlink { server_id, .. } => {
                self.link_unlink(stores, command, (*server_id).map(Into::into))?
            }
            LinkManageParams::Rotate { .. } => self.link_rotate(stores, command)?,
        };
        Ok(LinkManaged {
            receipt: Receipt::done(command.id.into(), None),
            link_status: status,
        })
    }

    /// `link.manage` (`join`): makes this server the satellite of the hub that
    /// made the link. A satellite of that hub already has its link replaced,
    /// and keeps the one it has until the hub has granted another.
    fn link_join(
        &self,
        stores: &Stores,
        command: Command,
        link: &str,
    ) -> Result<LinkStatus, RpcError> {
        // Sent again after it joined, and so after the invite was spent.
        if carried_out(stores, command)? {
            return self.link_status(stores);
        }
        let invite = InviteLink::parse(link).ok_or_else(|| {
            RpcError::new(
                ErrorCode::Invalid,
                "that is not a link from `ritornelctl link invite`",
            )
        })?;
        let (changes, before) = {
            let changing = self.lock_own_link();
            let before = stores.server.hub_link().map_err(internal)?;
            // Refuse locally before the other hub spends the invite. Repairing
            // an existing link doesn't make this server a satellite again.
            if before.is_none() {
                self.local_library()?.refuse_join()?;
            }
            (*changing, before)
        };
        match &before {
            None => {}
            Some(held) if held.hub == invite.hub.into() && held.hub_public_key == invite.key => {}
            Some(held) if held.hub == invite.hub.into() => {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "that link names this server's hub with another key than the one it was \
                     linked with: if the hub is right, unlink this server first",
                )
                .with_reason(ErrorReason::AnotherKey));
            }
            Some(_) => {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "this server is linked to another hub: unlink it first, with `ritornelctl \
                     link unlink`",
                )
                .with_reason(ErrorReason::AnotherHub));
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
                    link::reach(address, invite.hub.into(), &invite.key, &*self.entropy)
                })
                .await;
                reached.map_err(|failed| {
                    tried.extend(failed);
                    format!("no route reached the hub. {}", tried.join("; "))
                })
            })
            .map_err(|why| {
                RpcError::new(ErrorCode::Unavailable, why).with_reason(ErrorReason::HubUnreachable)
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
                RpcError::new(ErrorCode::Conflict, why).with_reason(ErrorReason::Refused)
            })?;
        let link = HubLink {
            hub: invite.hub.into(),
            hub_public_key: invite.key,
            hub_name: untrusted_name(&descriptor.name),
            library_id: granted.library_id.into(),
            hub_epoch: granted.epoch,
            // Kept as the invite named them: which is best is decided again
            // at each dial (`link::candidates`).
            routes: invite.routes,
            token: SessionToken::new(granted.token.into_inner()),
            linked_at_ms: self.clock.now_ms(),
        };
        {
            let mut changing = self.lock_own_link();
            // Carried out by another call meanwhile.
            if carried_out(stores, command)? {
                return self.link_status(stores);
            }
            let again = before.is_some();
            // Looked for before the generation, which a creation moves on
            // too, so that the refusal says what got in the way.
            if !again {
                self.local_library()?
                    .refuse_join()
                    .map_err(|refused| refused.with_reason(ErrorReason::LinkChanged))?;
            }
            // A link made, replaced or ended while the hub answered is newer
            // than what it granted, though there be none again.
            if *changing != changes {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "this server's link changed while it was joining: join again if it is still \
                     to be",
                )
                .with_reason(ErrorReason::LinkChanged));
            }
            // Checked again as it is written: the library the hub holds is
            // known only now, and this server may have been unlinked, or
            // linked elsewhere, meanwhile.
            let mut linked_role = None;
            let mut link_up = || -> Result<bool, RpcError> {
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
                            .with_reason(ErrorReason::AnotherLibrary),
                            error => failed(Error::Store(error)),
                        })?
                else {
                    // Carried out by another call meanwhile.
                    return Ok(false);
                };
                info!(hub = %link.hub, library_id = %link.library_id, %address, again, "linked to a hub");
                linked_role = Some(super::role(identity.role));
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
            if let Some(new_role) = linked_role {
                this.role = new_role;
            }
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
        if let Err(error) = reschedule_transient_deliveries(&stores.server, self.clock.now_ms()) {
            warn!(%error, "could not reschedule outbox deliveries after linking");
        }
        self.deliveries.wake();
        self.link_status(stores)
    }

    /// Called under `own_link` before contacting the hub and again at commit.
    /// Creation takes `stores.library` before `own_link`, so never take it
    /// here.
    fn local_library(&self) -> Result<LocalLibrary, RpcError> {
        use ritornel_engine::Error as Engine;
        if lock(&self.this).role == ServerRole::Hub {
            return Ok(LocalLibrary::Hub);
        }
        match LibraryStore::check(&self.dir.library_db(), self.server_id) {
            Ok(_) => Ok(LocalLibrary::Unclaimed),
            Err(Engine::NoLibrary | Engine::NotTheHub { .. }) => Ok(LocalLibrary::None),
            Err(error) => Err(failed(Error::Library(error))),
        }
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
            self.services.bounds.hub_call_wait,
        ));
        let before = {
            let mut held = self.uplink.write().unwrap_or_else(PoisonError::into_inner);
            // A stop that began meanwhile holds this link to its deadline.
            // Both live under `self.uplink`, so stop and join serialize cleanly.
            if let Some(by) = held.stop_by {
                uplink.stop_by(by);
            }
            held.link.replace(Arc::clone(&uplink))
        };
        if let Some(before) = before {
            before.end();
            self.masters.let_go_unlinked();
        }
        uplink.reconnect(&self.open_sessions());
    }

    /// `link.manage` (`unlink`): on a hub, ends a satellite's link; on a
    /// satellite, its own, whether or not its hub answers.
    fn link_unlink(
        &self,
        stores: &Stores,
        command: Command,
        server_id: Option<Id>,
    ) -> Result<LinkStatus, RpcError> {
        // The receipt and the role are read with the link held still, so that
        // the command sent twice at once is carried out once and answered
        // twice.
        let mut changing = self.lock_own_link();
        if !carried_out(stores, command)? {
            let role = lock(&self.this).role;
            if role == ServerRole::Satellite {
                self.leave_hub(stores, server_id, command)?;
                *changing += 1;
            } else if let Some(satellite) = server_id {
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
            let uplink = self
                .uplink
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .link
                .take();
            Ok(Some((uplink, super::role(identity.role))))
        })?;
        let Some((uplink, new_role)) = left else {
            return Ok(());
        };
        // Publish the unlinked role before `uplink.end()` waits on active
        // holders; `own_link` remains held across teardown so `library.create`
        // cannot overtake this transition.
        let mut this = lock(&self.this);
        this.role = new_role;
        self.changed(&mut this);
        drop(this);
        self.publish(&ritornel_contract::Event::Players);
        if let Some(uplink) = uplink {
            info!(hub = %uplink.hub(), "this server is no longer linked to its hub");
            uplink.end();
        }
        #[cfg(feature = "media-session")]
        self.unfollow();
        self.forget_hub_library();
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
            unfinished.push(peer.clone());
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

    /// `link.manage` (`rotate`), on a satellite: asks the hub for another
    /// token, keeps it, and only then has the hub end the one before. A stop
    /// at any point leaves the satellite with a token the hub takes: the old
    /// one until the new is kept, and the new one after, which the hub's next
    /// hello confirms.
    fn link_rotate(&self, stores: &Stores, command: Command) -> Result<LinkStatus, RpcError> {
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
            .with_reason(ErrorReason::RotationUnconfirmed));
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
                command_id: attempt.into(),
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
            Err(error) if error.reason() == Some(ErrorReason::AttemptUsed) => ask()?,
            asked => asked?,
        };
        let new = SessionToken::new(renewed.token.into_inner());
        let mut changing = self.lock_own_link();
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
                &link_renew_proof(
                    self.server_id,
                    peer,
                    &held.token_hash,
                    params.command_id.into(),
                ),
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
            id: params.command_id.into(),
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
                .with_reason(ErrorReason::AttemptUsed),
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
            token: SecretString::new(token.expose()),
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
        if params.track_ids.len() > MAX_TRACKS_ASKED {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                format!("ask for at most {MAX_TRACKS_ASKED} tracks at a time"),
            ));
        }
        let tracks = library
            .tracks(
                &params
                    .track_ids
                    .iter()
                    .map(|&id| id.into())
                    .collect::<Vec<_>>(),
            )
            .map_err(internal)?
            .iter()
            .map(|track| track.as_ref().map(super::playback::track))
            .collect();
        let release = match params.release_id {
            Some(release) => library
                .release_tracks(release.into())
                .map_err(internal)?
                .map(|tracks| tracks.iter().map(super::playback::track).collect()),
            None => None,
        };
        Ok(LinkTracks {
            tracks,
            release,
            listener_id: (Catalog::first_listener(library.store()).map_err(internal)?)
                .map(Into::into),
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
        let copies = Catalog::copies(library.store(), params.track_id.into(), self.server_id)
            .map_err(internal)?
            .into_iter()
            .filter_map(|copy| {
                let path = copy.path(&roots)?;
                Some(HubCopy {
                    source_item_id: copy.source_item().into(),
                    revision: copy.revision_number(),
                    audio_asset_id: copy.asset().into(),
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
        let copy = Catalog::copies(library.store(), appearance, self.server_id)
            .ok()?
            .into_iter()
            .find(|copy| copy.source_item() == source_item && copy.revision_number() == revision)?;
        Some((copy, roots))
    }

    /// `link.observation`, on a hub: one listen from a satellite's outbox, taken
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

    pub(super) fn link_observation(
        &self,
        stores: &Stores,
        session: &Session,
        params: LinkObservationParams,
    ) -> Result<LinkObserved, RpcError> {
        let Some(peer) = session.peer() else {
            return Err(RpcError::new(
                ErrorCode::Forbidden,
                "link.observation is for a satellite's link session",
            ));
        };
        // What another machine sends is checked before the record's
        // arithmetic sees it: a record of the version this hub reads, and
        // no time or count beyond what any clock or track reaches. Another
        // version is refused first, whatever its shape.
        if let Some(v) = params
            .record
            .get("recordVersion")
            .and_then(serde_json::Value::as_u64)
            && v != u64::from(LISTEN_RECORD_VERSION)
        {
            return Err(unread_version(v));
        }
        if !plausible(&params.record) {
            return Err(malformed(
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
            .with_reason(ErrorReason::BadSendStamps));
        }
        let record: ListenRecord = serde_json::from_value(params.record)
            .map_err(|error| malformed(format!("that is not a listen: {error}")))?;
        // Not dead: Serde also reads a positional array, which `get` skips.
        if record.record_version != LISTEN_RECORD_VERSION {
            return Err(unread_version(record.record_version.into()));
        }
        if !record.context_is_named() {
            return Err(malformed(
                "that listen's context ID is not of the entity its context kind names",
            ));
        }
        if Id::from(record.played_on_server_id) != peer
            || record.played_by() != peer
            || Id::from(record.observation_id) != Id::from(params.command_id)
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
            .history()
            .ingest_listen(
                &record,
                SendStamps {
                    sent_at_ms: params.sent_at_ms,
                    sent_mono_ms: params.sent_mono_ms,
                    sent_boot: params.sent_boot_id.into(),
                },
                session.client(),
            )
            .map_err(ingest_refused)?;
        let taken = match ingested {
            Ingested::Stored(_) => {
                // A play that counts may now be scrobbled, here.
                self.wake_scrobbler();
                ObservationTaken::Stored
            }
            Ingested::Duplicate => ObservationTaken::Duplicate,
            Ingested::Conflict => {
                warn!(
                    observation_id = %record.observation_id,
                    satellite = %peer,
                    "a satellite sent a listen the record holds otherwise"
                );
                ObservationTaken::Conflict
            }
        };
        Ok(LinkObserved {
            receipt: Receipt::done(params.command_id, None),
            taken,
        })
    }

    /// On a satellite, delivers the listens whose turn has come to its hub,
    /// with `link.observation` on the server's own connection, as local
    /// delivery writes to a library. `None` on any other server.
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
        let send = |record: &ListenRecord| {
            let stamps = stamps();
            let params = LinkObservationParams {
                command_id: Id::from(record.observation_id).into(),
                record: serde_json::to_value(record)?,
                sent_at_ms: stamps.sent_at_ms,
                sent_mono_ms: stamps.sent_mono_ms,
                sent_boot_id: stamps.sent_boot.into(),
            };
            let answer = uplink
                .call(LinkObservation::NAME, serde_json::to_value(params)?)
                .map_err(listen_refused)?;
            taken_by_hub(record, serde_json::from_value(answer)?)
        };
        Some(
            deliver_listens_to(
                &stores.server,
                &Destination {
                    library,
                    ingest: &send,
                },
                clock,
                after_ingest,
                HUB_BACKOFF_MS,
                &|| uplink.stopped(),
            )
            .inspect(|done| {
                for (listen, reason) in &done.quarantined {
                    let listen_id =
                        listen.map_or_else(|| "<corrupt>".to_owned(), |id| id.to_string());
                    warn!(
                        %listen_id,
                        %reason,
                        "a listen was permanently rejected and quarantined in the outbox; \
                         inspect or discard it with `ritornel-server outbox`"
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
                    server_id: link.hub.into(),
                    name: link.hub_name,
                    library_id: link.library_id.into(),
                    epoch: link.hub_epoch,
                    routes: link.routes,
                    linked_at_ms: link.linked_at_ms,
                    answers: None,
                    since_at_ms: None,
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
                    server_id: session.peer.into(),
                    name: session.label,
                    linked_at_ms: session.created_at_ms,
                    permissions: session.permissions.to_vec(),
                    token_role: session.permissions.exact_role(session.role.as_ref()),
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
    use ritornel_contract::PlayerId;
    use serde_json::json;

    /// Whether a link carries the call named `method` with `params`. A
    /// name that is no method is carried by nothing.
    fn carried(method: &str, params: Option<&serde_json::Value>) -> bool {
        ritornel_contract::methods::method(method).is_some_and(|row| from_a_link(row, params))
    }

    #[test]
    fn a_link_carries_what_a_satellite_sends() {
        let player = json!({ "playerId": PlayerId::from(Id::from_bytes([7; 16])) });
        for (method, params) in [
            ("server.hello", json!({})),
            ("players.list", json!({})),
            ("link.tracks", json!({})),
            ("link.copies", json!({})),
            ("link.observation", json!({})),
            ("link.event", json!({})),
            ("link.ping", json!({})),
            ("link.renew", json!({})),
            ("link.confirm", json!({})),
            ("artists.list", json!({})),
            ("library.setRating", json!({})),
            ("imports.stage", json!({})),
            ("jobs.cancel", json!({})),
            ("playback.move", json!({})),
            ("playback.pause", player.clone()),
            ("queue.edit", player.clone()),
            (
                "events.subscribe",
                json!({ "topics": ["library", "jobs", "players"] }),
            ),
            (
                "events.subscribe",
                json!({
                    "playerId": PlayerId::from(Id::from_bytes([7; 16])),
                    "topics": ["playback", "progress", "queue"],
                }),
            ),
            ("events.unsubscribe", json!({ "topics": ["library"] })),
        ] {
            assert!(carried(method, Some(&params)), "{method} {params}");
        }
    }

    #[test]
    fn a_link_carries_nothing_else() {
        for (method, params) in [
            ("link.invite", json!({})),
            ("link.manage", json!({})),
            ("link.status", json!({})),
            // The hub hands a queue off to a satellite, never the other way.
            ("link.handoff", json!({})),
            ("server.status", json!({})),
            ("ops.logs", json!({})),
            ("server.settings", json!({})),
            ("server.setSettings", json!({})),
            ("server.backup", json!({})),
            ("servers.list", json!({})),
            ("media.token", json!({})),
            ("ops.db", json!({})),
            ("ops.table", json!({})),
            ("ops.runtime", json!({})),
            ("transcode.run", json!({})),
            ("lastfm.signInStart", json!({})),
            ("sources.add", json!({})),
            ("devices.addFolder", json!({})),
            ("library.wipe", json!({})),
            // The hub's own player is reached only by naming it.
            ("playback.pause", json!({})),
            ("playback.pause", json!({ "playerId": null })),
            ("queue.edit", json!({ "playerId": "not an ID" })),
            ("events.subscribe", json!({ "topics": ["servers"] })),
            ("events.subscribe", json!({ "topics": ["playback"] })),
            ("events.subscribe", json!({})),
        ] {
            assert!(!carried(method, Some(&params)), "{method} {params}");
        }
        assert!(!carried("playback.pause", None));
    }

    #[test]
    fn a_name_from_another_machine_is_kept_short_and_plain() {
        assert_eq!(untrusted_name("  desk\u{7}\n"), "desk");
        assert_eq!(untrusted_name("\u{1b}"), "Ritornel server");
        assert_eq!(untrusted_name(&"x".repeat(500)).len(), MAX_CLIENT_TEXT);
    }

    #[test]
    fn listen_id_held_by_another_observation_is_quarantined() {
        let mismatch = ingest_refused(ritornel_engine::Error::CommandMismatch {
            command: ritornel_engine::Id::from_bytes([7; 16]),
        });
        assert_eq!(mismatch.known_kind(), ErrorCode::IdempotencyMismatch);
        assert!(matches!(
            listen_refused(mismatch),
            ritornel_engine::Error::RejectedListen(_)
        ));
    }

    #[test]
    fn bad_listen_is_retried() {
        let bad = ingest_refused(ritornel_engine::Error::BadListen("no such listener"));
        assert_eq!((bad.known_kind(), bad.reason()), (ErrorCode::Invalid, None));
        assert!(matches!(
            listen_refused(bad),
            ritornel_engine::Error::Playback(_)
        ));
    }

    #[test]
    fn permanent_listen_rejection_only_quarantines_listen_specific_errors() {
        let permanent = |error| {
            matches!(
                listen_refused(error),
                ritornel_engine::Error::RejectedListen(_)
            )
        };
        for error in [
            RpcError::new(ErrorCode::IdempotencyMismatch, "idempotency mismatch"),
            malformed("no clock reaches"),
        ] {
            assert!(permanent(error.clone()), "should be quarantined: {error:?}");
        }
        let mut later_code = RpcError::new(ErrorCode::parse("quota_spent"), "a newer hub's code");
        for retryable in [true, false] {
            later_code.data.retryable = retryable;
            assert!(!permanent(later_code.clone()), "{later_code:?}");
        }
        for error in [
            not_a_hub(),
            RpcError::new(ErrorCode::Invalid, "its listener is not in this library"),
            RpcError::new(ErrorCode::Invalid, "later").with_detail("reason", "future_reason"),
            RpcError::new(ErrorCode::Invalid, "bad stamps").with_reason(ErrorReason::BadSendStamps),
            RpcError::new(ErrorCode::Invalid, "say hello first")
                .with_reason(ErrorReason::HelloRequired),
            unread_version(0),
            unread_version(u64::from(LISTEN_RECORD_VERSION) + 1),
            RpcError::new(ErrorCode::Forbidden, "revoked or wrong role"),
            RpcError::new(ErrorCode::NotFound, "method not found"),
            RpcError::new(ErrorCode::Unavailable, "hub unreachable"),
            RpcError::new(ErrorCode::Conflict, "database busy"),
            RpcError::new(ErrorCode::Internal, "transient failure"),
        ] {
            assert!(
                !permanent(error.clone()),
                "should stay transient: {error:?}"
            );
        }
    }

    #[test]
    fn hub_receipt_for_another_command_or_not_done_keeps_listen_in_outbox() {
        use crate::testing::{Scratch, SetClock, stage_closed};

        const T0: i64 = 1_794_776_400_000;
        let scratch = Scratch::new();
        let db_path = scratch.path().join("server.db");
        let clock = Arc::new(SetClock::at(T0));
        let store = ritornel_engine::ServerStore::open(
            &db_path,
            clock.clone(),
            Arc::new(ritornel_engine::OsEntropy),
        )
        .unwrap();
        let listen = Id::from_bytes([0x11; 16]);
        stage_closed(&db_path, listen, T0);
        clock.set(T0 + 200_000);
        // A receipt for `command`, or for the listen's own when `None`.
        let pass = |command: Option<Id>, status| {
            let ingest = |record: &ListenRecord| {
                let command = command.unwrap_or(record.observation_id.into());
                let answer = LinkObserved {
                    receipt: Receipt {
                        status,
                        ..Receipt::done(command.into(), None)
                    },
                    taken: ObservationTaken::Stored,
                };
                taken_by_hub(record, answer)
            };
            let to = Destination {
                library: Id::from_bytes([0x77; 16]),
                ingest: &ingest,
            };
            deliver_listens_to(&store, &to, &*clock, &|| Ok(()), HUB_BACKOFF_MS, &|| false).unwrap()
        };
        let another = Id::from_bytes([0x12; 16]);
        for (command, status) in [
            (Some(another), ReceiptStatus::Done),
            (None, ReceiptStatus::Accepted),
        ] {
            let done = pass(command, status);
            assert!(done.delivered.is_empty(), "{done:?}");
            assert!(done.quarantined.is_empty(), "{done:?}");
            let [kept] = ritornel_playback::outbox_listens(&store, false)
                .unwrap()
                .try_into()
                .unwrap();
            assert_eq!(kept.listen_id, Some(listen));
            assert_eq!(kept.status, ritornel_playback::OutboxStatus::Retrying);
            clock.set(done.next_due_ms.unwrap());
        }
        let done = pass(None, ReceiptStatus::Done);
        assert_eq!(done.delivered, [listen]);
        assert!(
            ritornel_playback::outbox_listens(&store, false)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn unread_listen_record_version_stays_in_outbox_for_retry() {
        use crate::testing::{Scratch, SetClock, stage_closed};

        const T0: i64 = 1_794_776_400_000;
        // What a hub that reads only later records answers, and one that
        // reads only earlier ones.
        for v in [0, u64::from(LISTEN_RECORD_VERSION) + 1] {
            let scratch = Scratch::new();
            let db_path = scratch.path().join("server.db");
            let clock = Arc::new(SetClock::at(T0));
            let store = ritornel_engine::ServerStore::open(
                &db_path,
                clock.clone(),
                Arc::new(ritornel_engine::OsEntropy),
            )
            .unwrap();
            let listen = Id::from_bytes([0x11; 16]);
            stage_closed(&db_path, listen, T0);
            clock.set(T0 + 200_000);
            let unread = unread_version(v);
            let pass = |ingest: &dyn Fn(&ListenRecord) -> _| {
                let to = Destination {
                    library: Id::from_bytes([0x77; 16]),
                    ingest,
                };
                deliver_listens_to(&store, &to, &*clock, &|| Ok(()), HUB_BACKOFF_MS, &|| false)
                    .unwrap()
            };
            let done = pass(&|_| Err(listen_refused(unread.clone())));
            assert!(done.quarantined.is_empty(), "version {v}: {done:?}");
            assert_eq!(done.failed.len(), 1);
            let [kept] = ritornel_playback::outbox_listens(&store, false)
                .unwrap()
                .try_into()
                .unwrap();
            assert_eq!(kept.listen_id, Some(listen));
            assert_eq!(kept.status, ritornel_playback::OutboxStatus::Retrying);
            // Once the two are updated, the same listen is sent and taken.
            clock.set(done.next_due_ms.unwrap());
            let done = pass(&|record| {
                assert_eq!(Id::from(record.observation_id), listen);
                Ok(DeliveryOutcome::Stored)
            });
            assert_eq!(done.delivered, [listen]);
            assert!(
                ritornel_playback::outbox_listens(&store, false)
                    .unwrap()
                    .is_empty()
            );
        }
    }
}
