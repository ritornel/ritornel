//! What a listener who chooses an album's cover is shown: the pictures there are,
//! and how far each service is. It asks nobody. See "The chooser" in
//! docs/internals/artwork.md.

use ritornel_contract::{AlbumRef, ArtworkKeyState};
use ritornel_engine::artwork::{
    ArtworkChoices, ArtworkKey, ArtworkPolicy, KeyKind, MissingPick, Picture, Rule, StoredAnswer,
    cover_keys,
};
use ritornel_engine::artwork_tiles::{Tiles, tiles};
use ritornel_engine::covers::CoverError;
use ritornel_engine::{Error, LibraryStore, ServerStore};
use tokio::time::Instant;

use super::{Album, look, one, pick_opens};
use crate::dispatch::{Core, lock};

/// All that there is to choose from for one album.
#[derive(Debug)]
pub(crate) struct Chooser {
    /// What is stored of it, and the choice in force.
    pub(crate) choices: ArtworkChoices,
    pub(crate) tiles: Tiles,
    /// Each source, what it is asked by, and how far it is.
    pub(crate) keys: Vec<(String, KeyKind, ArtworkKeyState)>,
    /// Why a picked cover does not show, where the cache does not have it.
    pub(crate) pick_state: Option<ArtworkKeyState>,
}

/// The chooser of this album, or of the release that its group shows. `None` when the
/// library has no such album.
pub(crate) fn chooser(
    core: &Core,
    server: &ServerStore,
    library: &LibraryStore,
    album: AlbumRef,
) -> Result<Option<Chooser>, CoverError> {
    let Some(choices) = library.artwork_choices(album)? else {
        return Ok(None);
    };
    let Some(album) = one(core, library, choices.record.clone())? else {
        return Ok(None);
    };
    let policy = match &core.services.cover_policy {
        Some(policy) => policy.clone(),
        None => ArtworkPolicy::shipped()
            .map_err(|_| Error::Corrupt("the shipped policy of covers cannot be read"))?,
    };
    let downloaded = choices.pictures.values().map(|picture| picture.hash);
    let pixels = core.covers().pixel_hashes(server, downloaded)?;
    let tiles = tiles(&album.input(), &policy, &choices, &pixels);
    let chosen = choices.chosen.as_ref();
    let pick = chosen
        .filter(|chosen| chosen.shown.is_none())
        .and_then(|chosen| {
            Some(MissingPick {
                release: choices.record.of.release,
                decision: chosen.id,
                picked: chosen.picked.clone()?,
            })
        });
    Ok(Some(Chooser {
        tiles,
        keys: keys(core, &album, &policy),
        pick_state: pick.map(|pick| pick_state(core, &pick)),
        choices,
    }))
}

/// How far each source is with what the album can be looked for by, in the order of
/// the policy.
fn keys(
    core: &Core,
    album: &Album,
    policy: &ArtworkPolicy,
) -> Vec<(String, KeyKind, ArtworkKeyState)> {
    let input = album.input();
    let services = core.services.covers.as_ref();
    let sources = services.map(|of| &of.sources[..]).unwrap_or_default();
    let open = cover_keys(&input, policy, sources);
    let state = |rule: Rule<'_>| {
        let is_of =
            |key: &&ArtworkKey| (key.key.source.as_str(), key.key.kind) == (rule.source, rule.kind);
        let asked = open.iter().find(is_of);
        if let Some(key) = asked {
            return Some(state_of(core, album, key, policy, true));
        }
        if let Some(key) = input.key_of(rule) {
            return Some(state_of(core, album, &key, policy, false));
        }
        // Nothing leads to a linked release that nobody may ask about.
        let is_unlinked = rule.kind == KeyKind::LinkedRelease && input.matched.is_some();
        is_unlinked.then(|| in_the_way(core, rule.source, true))?
    };
    let keys = policy
        .rules()
        .filter_map(|rule| Some((rule.source.to_owned(), rule.kind, state(rule)?)));
    keys.collect()
}

fn state_of(
    core: &Core,
    album: &Album,
    key: &ArtworkKey,
    policy: &ArtworkPolicy,
    is_taken: bool,
) -> ArtworkKeyState {
    use ArtworkKeyState as State;

    let source = &*key.key.source;
    let by = key.asked_by();
    let now_ms = core.clock_ms();
    let artwork = core.artwork();
    let tried = artwork.looks.tried(album.record.of.release, source);
    // Another key of the source may be what it is asked by.
    let tried = tried.filter(|_| is_taken);
    if tried.is_some_and(|tried| look::left(album, key, policy, &tried, now_ms).is_some()) {
        return State::Asking;
    }
    let has_any = |answer: &StoredAnswer| {
        let mut pictures = answer.offers.iter().map(|(_, picture)| *picture);
        pictures.any(|picture| picture != Picture::Dropped)
    };
    // What was said before counts, whoever may be asked now.
    match (album.stored(&by), key.told.as_deref()) {
        (Some(answer), _) if has_any(answer) => return State::There,
        (_, Some([])) => return State::NotThere,
        (Some(_), _) if look::left(album, key, policy, &Default::default(), now_ms).is_none() => {
            return State::NotThere;
        }
        _ => {}
    }
    let tried = lock(&artwork.tried)
        .get(&(album.record.of.release, by))
        .copied();
    let is_waiting = tried.is_some_and(|at| at + super::RETRY_AFTER > Instant::now());
    match in_the_way(core, source, is_taken) {
        Some(state) => state,
        None if is_waiting => State::NotNow,
        None => State::NotAsked,
    }
}

/// Why a source is not to be asked now, if it is not. `is_taken` says whether it may
/// be asked by the key that is meant.
fn in_the_way(core: &Core, source: &str, is_taken: bool) -> Option<ArtworkKeyState> {
    let services = core.services.covers.as_ref();
    let Some(service) = services.and_then(|services| services.by_key(source)) else {
        let lacks_token = core.services.lookups.lacks_token(source);
        return Some(if lacks_token {
            ArtworkKeyState::NoToken
        } else {
            ArtworkKeyState::Off
        });
    };
    let now = Instant::now();
    match lock(&core.crediting().trouble).opens(now, service.description().key) {
        None => Some(ArtworkKeyState::TokenRefused),
        Some(_) if !is_taken => Some(ArtworkKeyState::Off),
        Some(at) if at > now => Some(ArtworkKeyState::NotNow),
        Some(_) => None,
    }
}

/// Why a picked cover does not show.
fn pick_state(core: &Core, pick: &MissingPick) -> ArtworkKeyState {
    let source = &pick.picked.source;
    // Nothing says where it is, or this version does not know its source at all.
    if pick.picked.address.is_none() || !core.services.lookups.has_service(source) {
        return ArtworkKeyState::NotThere;
    }
    let looked_for = core.artwork().looks.tried(pick.release, source);
    if looked_for.is_some_and(|tried| !tried.contains(&look::Tried::pick(pick))) {
        return ArtworkKeyState::Asking;
    }
    let tried = lock(&core.artwork().picks).get(&pick.decision).copied();
    if tried.is_some_and(|tried| tried.is_gone) {
        return ArtworkKeyState::NotThere;
    }
    if let Some(state) = in_the_way(core, source, true) {
        return state;
    }
    let services = core.services.covers.as_ref();
    let now = Instant::now();
    match services.and_then(|services| pick_opens(core, services, pick, now)) {
        Some(at) if at > now => ArtworkKeyState::NotNow,
        Some(_) => ArtworkKeyState::Asking,
        None => ArtworkKeyState::NotThere,
    }
}
