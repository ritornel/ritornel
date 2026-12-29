//! Puts folders together that are the discs of one release, and shows the
//! catalog as the matches of its albums have it. Three things have to hold for a
//! set: together the folders are the media of one release at MusicBrainz, they
//! were kept as one album here, and their audio came from one source. See
//! "Disc sets" in docs/internals/identity.md.

use std::collections::{BTreeMap, BTreeSet};

use ritornel_catalog::identification_store::StoredDecision;
use ritornel_catalog::reconciliation::{SetDisc, SetPart, SetParts, StoredSet};
use ritornel_domain::disc_in_title;
use ritornel_domain::identify::{Album, Candidate, Identifier, Outcome, Policy, Step, joint_media};
use ritornel_domain::normalize::core;

use crate::credit_sources::{RELEASE, credits_in};
use crate::identification::candidate;
use crate::{Error, LibraryStore};

/// Works the disc sets out again where any match has changed, and has the catalog
/// show what the matches say. Says whether anything changed.
pub fn reconcile(library: &LibraryStore, policy: &Policy) -> Result<bool, Error> {
    let Some(note) = library.unreconciled(policy)? else {
        return Ok(false);
    };
    library.reconcile(disc_sets(library, policy)?, note)
}

/// The folders that are together the discs of one release, as far as the matches say.
pub(crate) fn disc_sets(library: &LibraryStore, policy: &Policy) -> Result<Vec<StoredSet>, Error> {
    let mut sets = Vec::new();
    for album in library.set_parts(|decision| would_attach(policy, decision))? {
        for parts in packages(&album) {
            sets.extend(set_of(library, policy, &album.album, &parts)?);
        }
    }
    Ok(sets)
}

/// Whether this policy attaches what is found by a disc's ID, and is the one that this
/// was decided by, or keeps the matches of that. So nothing but its other discs held it.
/// Only such a suggestion is a part of a set, or is asked about.
pub fn would_attach(policy: &Policy, decision: &StoredDecision) -> bool {
    let made_by = &decision.versions.policy;
    let is_in_force = *made_by == policy.recorded_version() || policy.keeps_matches_of(made_by);
    let mut steps = policy.steps();
    is_in_force && steps.any(|of| matches!(of, Step::DiscId(_)) && of.outcome() == Outcome::Attach)
}

/// The releases of an album that were kept as one here, by where their files are or
/// what they are called, and whose audio is of one source.
///
/// A change to anything that decides a set raises `CATALOG_VERSION`: this, [`stem`],
/// [`set_of`], [`program`] and [`joint_media`] among them. Otherwise, up to the next release
/// of the program, a library that was looked at is not looked at again for it, not even by
/// a start.
fn packages(album: &SetParts) -> Vec<Vec<&SetPart>> {
    let mut packages: Vec<Vec<&SetPart>> = Vec::new();
    for part in &album.parts {
        let is_with = |package: &Vec<&SetPart>| {
            let mut others = package.iter();
            others.any(|other| {
                part.source.is_some()
                    && part.source == other.source
                    && (are_in_one_folder(part, other, &album.others)
                        || have_one_title(part, other)
                        || are_named_as_one(part, other))
            })
        };
        let (with, without): (Vec<_>, Vec<_>) = packages.into_iter().partition(is_with);
        packages = without;
        let package = with.into_iter().flatten().chain([part]);
        packages.push(package.collect());
    }
    packages.retain(|package| package.len() > 1);
    packages
}

/// Whether two releases have a folder to themselves: both are right in it, or one is
/// in it and the other beside that. The folder of an artist has other albums too, and
/// a library's root is nobody's.
fn are_in_one_folder(one: &SetPart, other: &SetPart, others: &BTreeSet<String>) -> bool {
    let folders: BTreeSet<&str> = [one, other]
        .into_iter()
        .flat_map(|part| part.folders.iter().map(String::as_str))
        .collect();
    let above = |folder: &&str| folder.rsplit_once('/').map(|(above, _)| above.to_owned());
    let shortest = folders.iter().min_by_key(|folder| folder.len());
    let within = |shared: &str| {
        let inside = |folder: &str| {
            let rest = folder.strip_prefix(shared);
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        let is_right_in = |folder: &&str| {
            inside(folder)
                && folder
                    .get(shared.len() + 1..)
                    .is_none_or(|rest| !rest.contains('/'))
        };
        let is_root = shared
            .split_once('/')
            .is_none_or(|(_, path)| path.is_empty());
        !is_root && folders.iter().all(is_right_in) && !others.iter().any(|folder| inside(folder))
    };
    shortest
        .is_some_and(|folder| within(folder) || above(folder).is_some_and(|above| within(&above)))
}

/// The title of an album without its notes, its disc or that it is a bonus.
fn stem(name: &str) -> Option<String> {
    let name = disc_in_title(name).map_or_else(|| name.to_owned(), |(name, _)| name);
    let mut stem = core(&name);
    for note in [" bonus disc", " bonus cd", " bonus tracks", " bonus"] {
        if let Some(bare) = stem.strip_suffix(note) {
            stem = bare.to_owned();
        }
    }
    Some(stem).filter(|stem| !stem.is_empty())
}

fn title_stem(part: &SetPart) -> Option<String> {
    stem(part.evidence.album.names.first()?)
}

fn have_one_title(one: &SetPart, other: &SetPart) -> bool {
    let stems = title_stem(one).zip(title_stem(other));
    stems.is_some_and(|(one, other)| one == other)
}

/// Whether two releases are each in a folder of one name, side by side. An artist's
/// folder may have other albums beside them, and the root of a library does not count.
fn are_named_as_one(one: &SetPart, other: &SetPart) -> bool {
    let named = |part: &SetPart| {
        let mut folders = part.folders.iter();
        let folder = folders.next().filter(|_| folders.next().is_none())?;
        let (above, name) = folder.rsplit_once('/')?;
        let stem = stem(name)?;
        above.contains('/').then(|| (above.to_owned(), stem))
    };
    let both = named(one).zip(named(other));
    both.is_some_and(|(one, other)| one == other)
}

/// The files of one release on one disc, as it numbers them.
struct DiscOf<'a> {
    part: &'a SetPart,
    album: Album,
    items: Vec<i64>,
}

fn discs_of(part: &SetPart) -> Vec<DiscOf<'_>> {
    let mut discs: BTreeMap<u32, DiscOf<'_>> = BTreeMap::new();
    for (file, copies) in part.evidence.album.files.iter().zip(&part.files) {
        let disc = discs
            .entry(file.disc.unwrap_or(1))
            .or_insert_with(|| DiscOf {
                part,
                album: Album {
                    files: Vec::new(),
                    ..part.evidence.album.clone()
                },
                items: Vec::new(),
            });
        disc.album.files.push(file.clone());
        disc.items.extend(copies);
    }
    discs.into_values().collect()
}

/// The set that these releases are, by one that any of them is matched to. Two that are
/// the same disc make none, as nothing says which of them it has.
fn set_of(
    library: &LibraryStore,
    policy: &Policy,
    album: &str,
    parts: &[&SetPart],
) -> Result<Option<StoredSet>, Error> {
    let discs: Vec<DiscOf<'_>> = parts.iter().flat_map(|part| discs_of(part)).collect();
    let albums: Vec<Album> = discs.iter().map(|disc| disc.album.clone()).collect();
    let editions: BTreeSet<&String> = parts.iter().filter_map(|of| of.edition.as_ref()).collect();
    for edition in editions {
        let id = Identifier::given(RELEASE, edition);
        if parts.iter().any(|part| part.evidence.refused.contains(&id)) {
            continue;
        }
        let Some((release, titles)) = program(library, edition, parts)? else {
            continue;
        };
        let Some(media) = joint_media(&albums, &release, policy.limits()) else {
            continue;
        };
        // What held any of them has to be settled by the others.
        if parts.iter().any(|part| part.is_held) && release.part(&media).missing_audio() {
            continue;
        }
        let mut set: Vec<(usize, &DiscOf<'_>)> = media.into_iter().zip(&discs).collect();
        set.sort_by_key(|(medium, _)| *medium);
        let first = set.first().and_then(|(_, disc)| title_stem(disc.part));
        let discs = set.into_iter().map(|(medium, disc)| {
            let own = disc.part.evidence.album.names.first();
            let own = own.filter(|_| title_stem(disc.part) != first).cloned();
            let mut items = disc.items.clone();
            items.sort_unstable();
            SetDisc {
                disc: i64::try_from(medium).unwrap_or(i64::MAX).saturating_add(1),
                title: titles.get(medium).cloned().flatten().or(own),
                items,
            }
        });
        return Ok(Some(StoredSet {
            release: edition.clone(),
            album: album.to_owned(),
            discs: discs.collect(),
        }));
    }
    Ok(None)
}

/// A release with all its tracks by its media, and the titles of those.
type Program = (Candidate, Vec<Option<String>>);

/// What MusicBrainz said of this release, if it is stored.
fn program(
    library: &LibraryStore,
    edition: &str,
    parts: &[&SetPart],
) -> Result<Option<Program>, Error> {
    let document = library.release_document(edition)?;
    let Some(credits) = document.as_ref().and_then(credits_in) else {
        return Ok(None);
    };
    let mut release = candidate(&credits, None);
    let id = Identifier::given(RELEASE, edition);
    let matched = parts.iter().filter_map(|part| part.matched.as_ref());
    let mut matched = matched.filter(|of| of.edition.as_ref() == Some(&id));
    // Which media are no audio is said where a disc was looked up, and counts if every
    // lookup of the release says so.
    let mut said = matched.clone().map(|of| of.non_audio.clone());
    let first = said.next().unwrap_or_default();
    release.non_audio = said.fold(first, |mut all, of| {
        all.retain(|medium| of.contains(medium));
        all
    });
    if release.media.is_empty() {
        // One stored before its media were. A match that is a part of it has the tracks
        // of that part, and of two media the other has the rest.
        let mut matched = matched.by_ref().filter(|of| of.media.len() > 1);
        let known = matched
            .next()
            .map(|of| of.media.clone())
            .unwrap_or_default();
        release.media = matched.fold(known, |known, of| {
            let both = known.iter().zip(&of.media);
            both.map(|(a, b)| *a.max(b)).collect()
        });
        let rest = release
            .tracks
            .len()
            .saturating_sub(release.media.iter().sum());
        let mut unknown = release.media.iter_mut().filter(|tracks| **tracks == 0);
        if let (Some(tracks), None) = (unknown.next(), unknown.next()) {
            *tracks = rest;
        }
    }
    Ok(Some((release, credits.details.media_titles)))
}
