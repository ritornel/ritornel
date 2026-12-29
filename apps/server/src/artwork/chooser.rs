//! What a listener who chooses a picture is shown: the pictures there are,
//! and how far each service is. It asks nobody. See "The chooser" in
//! docs/internals/artwork.md.

use ritornel_contract::{ArtworkKeyState, ArtworkSubject};
use ritornel_engine::artwork::{
    ArtworkChoices, ArtworkKey, ArtworkPolicy, ArtworkRole, KeyKind, KnownBy, MissingPick, Picture,
    Rule, StoredAnswer, artwork_keys,
};
use ritornel_engine::artwork_tiles::{Tiles, tiles};
use ritornel_engine::covers::CoverError;
use ritornel_engine::needs::{Need, Operation};
use ritornel_engine::{Error, LibraryStore, ServerStore};
use tokio::time::Instant;

use super::{Wanted, look, one, pick_opens};
use crate::ArtworkRun;
use crate::dispatch::{Core, lock};

/// All that there is to choose from for one album or artist.
#[derive(Debug)]
pub(crate) struct Chooser {
    /// What is stored of it, and the choice in force.
    pub(crate) choices: ArtworkChoices,
    pub(crate) tiles: Tiles,
    /// Each source, what it is asked by, and how far it is.
    pub(crate) keys: Vec<(String, KeyKind, ArtworkKeyState)>,
    /// Why a picked picture does not show, where the cache does not have it.
    pub(crate) pick_state: Option<ArtworkKeyState>,
}

/// The chooser of this, which for a group is that of the release that it shows. `None`
/// when the library has no such album or artist.
pub(crate) fn chooser(
    core: &Core,
    server: &ServerStore,
    library: &LibraryStore,
    subject: ArtworkSubject,
) -> Result<Option<Chooser>, CoverError> {
    read(core, server, library, || library.artwork_choices(subject))
}

pub(super) fn read(
    core: &Core,
    server: &ServerStore,
    library: &LibraryStore,
    choices: impl FnOnce() -> Result<Option<ArtworkChoices>, Error>,
) -> Result<Option<Chooser>, CoverError> {
    // A lane stores each answer before marking it tried or ending. Read in reverse
    // order so completion cannot get ahead of the pictures in this response.
    let mut looks = core.artwork().looks.snapshot();
    let Some(choices) = choices()? else {
        return Ok(None);
    };
    let Some(wanted) = one(core, library, choices.record.clone())? else {
        return Ok(None);
    };
    let progress = looks.remove(&wanted.of()).unwrap_or_default();
    let shipped;
    let policies = match &core.services.artwork_policies {
        Some(policies) => policies,
        None => {
            let policies = ArtworkRun::default().policies();
            shipped = policies.map_err(|error| CoverError::Failed(error.to_string()))?;
            &shipped
        }
    };
    let policy = policies.of(wanted.of().role());
    let downloaded = choices.pictures.values().map(|picture| picture.hash);
    let pixels = core.covers().pixel_hashes(server, downloaded)?;
    let tiles = tiles(&*wanted.input(), policy, &choices, &pixels);
    let chosen = choices.chosen.as_ref();
    let pick = chosen
        .filter(|chosen| chosen.shown.is_none())
        .and_then(|chosen| {
            Some(MissingPick {
                of: choices.record.of.of,
                decision: chosen.id,
                picked: chosen.picked()?.clone(),
            })
        });
    Ok(Some(Chooser {
        tiles,
        keys: keys(core, &wanted, policy, &progress),
        pick_state: pick.map(|pick| pick_state(core, &pick, &progress)),
        choices,
    }))
}

/// How far each source is with what this can be looked for by, in the order of
/// the policy.
fn keys(
    core: &Core,
    wanted: &Wanted,
    policy: &ArtworkPolicy,
    progress: &look::Progress,
) -> Vec<(String, KeyKind, ArtworkKeyState)> {
    let input = wanted.input();
    let providers = core.providers();
    let services = providers.artwork.as_ref();
    let sources = services.map(|of| of.sources_for(wanted.of().role()));
    let open = artwork_keys(&*input, policy, sources.unwrap_or_default());
    // Nobody is asked for a picture of an artist before that is known.
    let learns = learns(core, wanted, progress);
    let role = wanted.of().role();
    let state = |rule: Rule<'_>| {
        if let Some(state) = &learns {
            return Some(state.clone());
        }
        let is_of =
            |key: &&ArtworkKey| (key.key.source.as_str(), key.key.kind) == (rule.source, rule.kind);
        let asked = open.iter().find(is_of);
        if let Some(key) = asked {
            return Some(state_of(core, wanted, key, policy, progress, true));
        }
        if let Some(key) = input.key_of(rule) {
            return Some(state_of(core, wanted, &key, policy, progress, false));
        }
        // Nothing leads to a linked release that nobody may ask about.
        let of = &wanted.record.of;
        let is_matched = of.matched().is_some() && !of.is_suggested();
        let is_unlinked = rule.kind == KeyKind::LinkedRelease && is_matched;
        is_unlinked.then(|| in_the_way(core, (role, rule.source), true))?
    };
    let keys = policy
        .rules()
        .filter_map(|rule| Some((rule.source.to_owned(), rule.kind, state(rule)?)));
    keys.collect()
}

fn state_of(
    core: &Core,
    wanted: &Wanted,
    key: &ArtworkKey,
    policy: &ArtworkPolicy,
    progress: &look::Progress,
    is_taken: bool,
) -> ArtworkKeyState {
    use ArtworkKeyState as State;

    let source = &*key.key.source;
    let by = key.asked_by();
    let now_ms = core.clock_ms();
    // Another key of the source may be what it is asked by.
    let tried = progress.get(source).filter(|_| is_taken);
    if tried.is_some_and(|tried| look::left(wanted, key, policy, tried, now_ms).is_some()) {
        return State::Asking;
    }
    let has_any = |answer: &StoredAnswer| {
        let mut offers = answer.offers.iter();
        offers.any(|of| of.picture != Picture::Dropped)
    };
    // What was said before counts, whoever may be asked now.
    match (wanted.stored(&by), key.told.as_deref()) {
        (Some(answer), _) if has_any(answer) => return State::There,
        (_, Some([])) => return State::NotThere,
        (Some(_), _) if look::left(wanted, key, policy, &Default::default(), now_ms).is_none() => {
            return State::NotThere;
        }
        _ => {}
    }
    let is_waiting = is_waiting(core, &wanted.offers_need(&by));
    match in_the_way(core, (wanted.of().role(), source), is_taken) {
        Some(state) => state,
        None if is_waiting => State::NotNow,
        None => State::NotAsked,
    }
}

/// How far it is to know what an artist links to, while nobody can be asked for a
/// picture of them for want of that. While a listener has that asked, all wait for it,
/// also where it was known before: what was found by it may change, and they are asked
/// next.
fn learns(core: &Core, wanted: &Wanted, progress: &look::Progress) -> Option<ArtworkKeyState> {
    use ArtworkKeyState as State;

    if !matches!(wanted.record.of.known_by, KnownBy::Artist(_)) {
        return None;
    }
    let providers = core.providers();
    let services = providers.artwork.as_ref()?;
    let source = services.links.as_ref()?.description().key;
    if progress.contains_key(source) {
        return Some(State::Asking);
    }
    if wanted.links.is_some() {
        return None;
    }
    wanted.to_learn(services, core.clock_ms())?;
    let now = Instant::now();
    let opens = lock(&core.reconciler().availability).opens(now, source);
    let is_waiting = is_waiting(core, &wanted.need(source, Operation::Links, &[]));
    Some(if opens == Some(now) && !is_waiting {
        State::NotAsked
    } else {
        State::NotNow
    })
}

/// Whether this failed, and is not tried again by itself yet.
fn is_waiting(core: &Core, need: &Need) -> bool {
    core.reconciler().attempts.until(need).is_some()
}

/// Why a source is not to be asked now, if it is not. `is_taken` says whether it may
/// be asked by the key that is meant.
fn in_the_way(
    core: &Core,
    (role, source): (ArtworkRole, &str),
    is_taken: bool,
) -> Option<ArtworkKeyState> {
    let providers = core.providers();
    let services = providers.artwork.as_ref();
    let Some(service) = services.and_then(|services| services.by_key(role, source)) else {
        let lacks_token = providers.lacks_token(source);
        return Some(if lacks_token {
            ArtworkKeyState::NoToken
        } else {
            ArtworkKeyState::Off
        });
    };
    let now = Instant::now();
    let availability = lock(&core.reconciler().availability);
    match availability.opens(now, service.description().key) {
        None if availability.pauses.contains(source) => Some(ArtworkKeyState::NotNow),
        None => Some(ArtworkKeyState::TokenRefused),
        Some(_) if !is_taken => Some(ArtworkKeyState::Off),
        Some(at) if at > now => Some(ArtworkKeyState::NotNow),
        Some(_) => None,
    }
}

/// Why a picked picture does not show.
fn pick_state(core: &Core, pick: &MissingPick, progress: &look::Progress) -> ArtworkKeyState {
    let source = &pick.picked.source;
    let providers = core.providers();
    // Nothing says where it is, or this version does not know its source at all.
    if pick.picked.address.is_none() || !providers.has(source) {
        return ArtworkKeyState::NotThere;
    }
    let looked_for = progress.get(source.as_str());
    if looked_for.is_some_and(|tried| !tried.contains(&look::Tried::pick(pick))) {
        return ArtworkKeyState::Asking;
    }
    if lock(&core.artwork().gone).contains(&pick.decision) {
        return ArtworkKeyState::NotThere;
    }
    if let Some(state) = in_the_way(core, (pick.of.role(), source), true) {
        return state;
    }
    let services = providers.artwork.as_ref();
    let now = Instant::now();
    match services.and_then(|services| pick_opens(core, services, pick, now)) {
        Some(at) if at > now => ArtworkKeyState::NotNow,
        Some(_) => ArtworkKeyState::Asking,
        None => ArtworkKeyState::NotThere,
    }
}
