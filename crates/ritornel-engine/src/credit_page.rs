//! The page of an album's credits, from what is stored of it: worked out each
//! time that it is read, from the titles that the album's tracks have now.
//! See "Reading them" in docs/internals/album-credits.md.

use std::collections::{BTreeMap, BTreeSet};

pub use ritornel_catalog::artwork_store::PersonPortraits;
use ritornel_catalog::artwork_store::{ARTIST, DISCOGS_ARTIST, PersonId, StoredLinks};
use ritornel_catalog::credit_store::CreditsSnapshot;
pub use ritornel_catalog::credit_store::{CreditEvidence, MatchEvidence};
use ritornel_contract::{
    AlbumCredits, AlbumDetails, AlbumLabel, CreditEntry, CreditHeading, CreditRole, CreditSection,
    ImageId, MAX_CREDITS_BYTES, MAX_ENTRY_ROLES, TrackId, TrackSpan,
};
pub use ritornel_domain::credits::{BandLineup, Page, Words};
use ritornel_domain::credits::{
    Credits, Entry, EntryRole, Heading, Key, PersonSignals, Release, Section, Verified, arrange,
    is_compatible, merge,
};
use ritornel_domain::identify::{Identifier, Policy, shortened};
use ritornel_source::{ExternalId, ReleaseCredits, class, is_placeholder};
use serde::Serialize;

use crate::album_credits::{identifier, release};
use crate::credit_sources::{
    Document, Linked, MOST_EDITIONS, Matched, Said, Stored, Subject, credits_in, external,
};

/// What counts in an album's credits, as the services said it.
#[derive(Debug, Default)]
pub struct Counted {
    /// The release that it is matched to.
    pub release: Option<ReleaseCredits>,
    /// Its editions, each once, by the ID that its source has it by now.
    pub editions: Vec<ReleaseCredits>,
    /// The place among those of the one that the release links to.
    pub linked: Option<usize>,
    /// What is known of all that is stored of it.
    pub stored: Stored,
    /// What is damaged.
    pub damaged: Vec<Subject>,
}

fn subject(source: &str, id: &Identifier) -> Subject {
    Subject {
        source: source.to_owned(),
        id: id.clone(),
    }
}

/// What the release of this document links to: its editions elsewhere, and
/// their albums.
pub fn links_in(document: &Document) -> Vec<Identifier> {
    links(credits_in(document).as_ref())
}

fn links(release: Option<&ReleaseCredits>) -> Vec<Identifier> {
    let links = release.into_iter().flat_map(|of| &of.links);
    links.map(identifier).collect()
}

impl Counted {
    /// What the release that it is matched to links to.
    pub fn links(&self) -> Vec<Identifier> {
        links(self.release.as_ref())
    }

    /// Reads what is stored. The editions are those of the choices that are
    /// usable. Where sources differ, the order of `evidence.sources` decides. `policy` tells
    /// whether one that the release links to is the same
    /// album, as it does when it is chosen. Without one nothing is tested.
    /// `takes` tells whether a source is asked about a link as a release.
    pub fn of(
        evidence: &MatchEvidence,
        policy: Option<&Policy>,
        takes: impl Fn(&str, &Identifier) -> bool,
    ) -> Self {
        let album = &evidence.album;
        let mut counted = Self::default();
        let mut read = BTreeMap::new();
        for (of, (document, asked)) in &evidence.documents {
            let credits = credits_in(document);
            if credits.is_none() && matches!(document.said, Said::Found(_)) {
                counted.damaged.push(of.clone());
                continue;
            }
            counted.stored.asked.insert(of.clone(), *asked);
            read.extend(credits.map(|credits| (of, credits)));
        }
        let mut of_release = evidence.sources.iter();
        counted.release = of_release.find_map(|source| read.remove(&subject(source, &album.to)));
        let mut known = BTreeSet::new();
        for source in &evidence.sources {
            let links = counted.links().into_iter();
            let links: Vec<_> = links.filter(|link| takes(source, link)).collect();
            if policy.is_some_and(|of| counted.is_refuted(album, source, &links, &read, of)) {
                let of = (album.to.clone(), source.clone());
                counted.stored.refuted.insert(of);
            }
            let choice = counted.stored.usable(album, source);
            for id in choice.into_iter().flat_map(|choice| &choice.documents) {
                let edition = read.remove(&subject(source, id));
                let Some(edition) = edition.filter(|of| known.insert(of.edition.clone())) else {
                    continue;
                };
                if choice.is_some_and(|choice| choice.linked.as_ref() == Some(id)) {
                    counted.linked.get_or_insert(counted.editions.len());
                }
                counted.editions.push(edition);
            }
        }
        counted
    }

    /// Whether what is stored now speaks against the choice of a source: an
    /// edition is another album, or a link that decided on it is damaged.
    fn is_refuted(
        &self,
        album: &Matched,
        source: &str,
        links: &[Identifier],
        read: &BTreeMap<&Subject, ReleaseCredits>,
        policy: &Policy,
    ) -> bool {
        let mut linked = Linked::default();
        let stored = links.iter().map(|link| subject(source, link));
        let stored = stored.filter(|of| self.stored.asked.contains_key(of) || self.is_damaged(of));
        for of in stored.take(MOST_EDITIONS) {
            if self.is_damaged(&of) {
                return true;
            }
            if let (Some(release), Some(there)) = (&self.release, read.get(&of))
                && linked.test(release, of.id, there.clone(), policy).is_ok()
            {
                break;
            }
        }
        let chosen = album.choices.get(source).into_iter();
        let mut chosen = chosen.flat_map(|choice| &choice.documents);
        chosen.any(|id| linked.rejects(id, read.get(&subject(source, id))))
    }

    fn is_damaged(&self, of: &Subject) -> bool {
        self.damaged.contains(of)
    }

    /// The releases that were read.
    pub fn releases(&self) -> impl Iterator<Item = Identifier> {
        let all = self.release.iter().chain(&self.editions);
        all.map(|of| identifier(&of.edition))
    }

    /// The MusicBrainz ID of everybody whom a release that was read credits, or is
    /// credited to.
    pub fn artists(&self) -> BTreeSet<&str> {
        let releases = self.release.iter().chain(&self.editions);
        let people = releases.flat_map(|of| {
            let credited = of.credits.iter().map(|credit| &credit.contributor);
            credited.chain(&of.album_artists)
        });
        let ids = people.filter_map(|of| of.ids.first());
        let ids = ids.filter(|id| id.scheme == ARTIST);
        ids.map(|id| id.value.as_str()).collect()
    }

    /// The MusicBrainz ID of each artist that the album is by.
    pub fn album_artists(&self) -> BTreeSet<&str> {
        let releases = self.release.iter().chain(&self.editions);
        let ids = releases.flat_map(|of| of.album_artists.iter().flat_map(|of| of.ids.first()));
        let ids = ids.filter(|id| id.scheme == ARTIST && !is_placeholder(&id.value));
        ids.map(|id| id.value.as_str()).collect()
    }

    /// The year that the album first came out: the first that any release gives, or
    /// `by_files` where that is before it. A copy is often a later edition.
    pub fn first_year(&self, by_files: Option<i32>) -> Option<i32> {
        let releases = self.release.iter().chain(&self.editions);
        let years = releases.filter_map(|of| of.pressing.year.map(i32::from));
        years.chain(by_files).min()
    }

    /// What the releases say of the album besides its credits, with those that say it. The
    /// release that it is matched to goes first, then the edition that this links to, and
    /// then the others with the tracks of the album. Each list is from the first that has
    /// any, as another pressing may be on another label.
    pub fn details(&self, titles: &[&str]) -> Option<(AlbumDetails, BTreeSet<Identifier>)> {
        let linked = self.linked.and_then(|at| self.editions.get(at));
        let is_other = |of: &&ReleaseCredits| is_compatible(titles, &release(of));
        let others = self.editions.iter().filter(is_other);
        let all = self.release.iter().chain(linked).chain(others);
        let mut details = AlbumDetails::default();
        let mut from = BTreeSet::new();
        for of in all {
            let said = &of.details;
            let mut gives = false;
            if details.labels.is_empty() {
                details.labels = labels_of(&said.labels);
                gives = !details.labels.is_empty();
            }
            for (known, said) in [
                (&mut details.genres, &said.genres),
                (&mut details.styles, &said.styles),
            ] {
                if known.is_empty() {
                    *known = each_once(said);
                    gives |= !known.is_empty();
                }
            }
            if gives {
                from.insert(identifier(&of.edition));
            }
        }
        (details != AlbumDetails::default()).then_some((details, from))
    }

    /// The credits of an album with these titles, with what is verified of the artists.
    /// For an album without editions the release that it is matched to stands alone.
    pub fn merged(&self, titles: &[&str], verified: &[Verified]) -> Merged {
        let recordings = self.release.as_ref().map(release);
        let editions = self.printed(titles);
        Merged {
            credits: merge(titles, &editions, recordings.as_ref(), verified),
            editions,
            recordings,
        }
    }

    /// The editions, as evidence of what was printed. Work on one pressing is from the
    /// release that the album is matched to and the edition that this links to, where
    /// either names any, whatever their tracks. The others are other pressings, and only
    /// count without those, where they have the tracks of the album.
    fn printed(&self, titles: &[&str]) -> Vec<Release> {
        let is_pressing = |of: &ritornel_domain::credits::Credit| of.class == class::PRESSING;
        let mut editions: Vec<Release> = self.editions.iter().map(release).collect();
        let matched = self.release.as_ref().map(release).map(|mut of| {
            of.acts.clear();
            of.credits.retain(is_pressing);
            of
        });
        let matched = matched.filter(|of| !of.credits.is_empty());
        let linked = self.linked.and_then(|at| editions.get(at));
        let is_known =
            matched.is_some() || linked.is_some_and(|of| of.credits.iter().any(is_pressing));
        let others = editions.iter_mut().enumerate();
        for (_, of) in others.filter(|(at, _)| Some(*at) != self.linked) {
            if is_known || !is_compatible(titles, of) {
                of.credits.retain(|of| !is_pressing(of));
            }
        }
        editions.extend(matched);
        editions
    }
}

/// The merged credits of an album, with what they are from.
#[derive(Debug)]
pub struct Merged {
    credits: Credits,
    editions: Vec<Release>,
    recordings: Option<Release>,
}

/// How the library knows each person that an album credits, by all their keys.
pub type Signals = BTreeMap<Vec<Key>, PersonSignals>;

impl Merged {
    /// How the library knows everybody credited on the album of `release`, with the
    /// portraits that show for them. `may_have` is as for [`CreditsSnapshot::portraits`].
    pub fn signals(
        &self,
        at: &CreditsSnapshot<'_>,
        release: crate::Id,
        may_have: impl Fn(&StoredLinks) -> bool,
    ) -> Result<(Signals, PersonPortraits), crate::Error> {
        let everybody = self.credits.values().flatten().filter(|of| !of.placeholder);
        let everybody: BTreeMap<&Vec<Key>, Option<PersonId>> = everybody
            .map(|of| (&of.keys, person_of(&of.keys)))
            .collect();
        let ids = everybody.keys().map(|keys| ids_in(keys).collect());
        let known = at.signals(release, &ids.collect::<Vec<_>>())?;
        let portraits = at.portraits(&everybody.values().flatten().copied().collect(), may_have)?;
        let signals = everybody.into_iter().zip(known);
        let signals = signals.map(|((keys, person), known)| {
            let has_portrait = person.is_some_and(|of| portraits.shown.contains_key(&of));
            let known = PersonSignals {
                has_portrait,
                ..known
            };
            (keys.clone(), known)
        });
        let signals = signals.collect();
        Ok((signals, portraits))
    }

    /// The page for the titles that the credits were merged for.
    pub fn page(
        &self,
        titles: &[&str],
        words: &Words,
        lineup: &BandLineup,
        signals: &Signals,
    ) -> Page {
        let recordings = self.recordings.as_ref();
        let (credits, editions) = (&self.credits, &self.editions);
        arrange(
            credits, titles, editions, recordings, words, lineup, signals,
        )
    }
}

/// How many labels, genres or styles an answer lists of each.
const MOST_DETAILS: usize = 50;

/// Each label once with each number that it gave. `none` is the word of Discogs for one that
/// gave no number.
fn labels_of(said: &[ritornel_source::Label]) -> Vec<AlbumLabel> {
    let mut labels: Vec<AlbumLabel> = Vec::new();
    for of in said {
        let name = of.name.trim();
        let number = of.catalogue_number.trim();
        let has_number = !number.is_empty() && !number.eq_ignore_ascii_case("none");
        let label = AlbumLabel {
            name: shortened(name.to_owned()),
            catalogue_number: has_number.then(|| shortened(number.to_owned())),
        };
        if !name.is_empty() && !labels.contains(&label) {
            labels.push(label);
        }
    }
    labels.truncate(MOST_DETAILS);
    labels
}

/// Each word once as it is shown, in the order that they are said.
fn each_once(said: &[String]) -> Vec<String> {
    let mut known = BTreeSet::new();
    let words = said.iter().map(|of| of.trim()).filter(|of| !of.is_empty());
    let words = words.map(|of| shortened(of.to_owned()));
    let words = words.filter(|of| known.insert(of.clone()));
    words.take(MOST_DETAILS).collect()
}

/// Whom to show a portrait of beside an entry: somebody in particular with an ID, who
/// is not only credited as a company is.
///
/// Where a source has them at MusicBrainz and another at Discogs, it is the MusicBrainz
/// ID alone. That both are one person may only be taken from their name, for this album
/// ([`Credited::keys`](ritornel_domain::credits::Credited::keys)), and a picture is kept
/// for all albums. Their ID at Discogs is then the one that MusicBrainz links to. That
/// holds where the MusicBrainz ID is none that can be used as well: they get none then.
fn person_of(keys: &[Key]) -> Option<PersonId> {
    let ids = || {
        keys.iter().filter_map(|key| match key {
            Key::Id(id) => Some(external(id)),
            Key::Name(_) => None,
        })
    };
    let at_musicbrainz = ids().find(|id| id.scheme == ARTIST);
    let id = at_musicbrainz.or_else(|| ids().find(|id| id.scheme == DISCOGS_ARTIST));
    person_by(&id?)
}

/// The same of an entry, which may be of nobody or of a company.
fn person_in(entry: &Entry) -> Option<PersonId> {
    person_of(&entry.keys).filter(|_| entry.may_have_portrait())
}

/// Everybody that these keys are of.
fn ids_in(keys: &[Key]) -> impl Iterator<Item = PersonId> {
    keys.iter().filter_map(|key| match key {
        Key::Id(id) => person_by(&external(id)),
        Key::Name(_) => None,
    })
}

/// Somebody by their ID at a service, where it is one that can be used.
pub(crate) fn person_by(id: &ExternalId) -> Option<PersonId> {
    if id.scheme == DISCOGS_ARTIST {
        let is_number = id.value.bytes().all(|byte| byte.is_ascii_digit());
        let number = id.value.parse().ok().filter(|number| *number > 0);
        return number.filter(|_| is_number).map(PersonId::Discogs);
    }
    let mbid = id.mbid_of(ARTIST).filter(|mbid| !is_placeholder(mbid))?;
    mbid.parse().ok().map(PersonId::MusicBrainz)
}

/// What went into an answer.
#[derive(Debug, Default)]
pub struct Filled {
    /// The releases that the entries in it are from.
    pub from: BTreeSet<Identifier>,
    /// Whoever in it may have a portrait and has none yet, each once, in order.
    pub without_portrait: Vec<PersonId>,
    /// Subset of [`without_portrait`](Self::without_portrait) that are untyped
    /// Discogs-only subjects credited solely under `Artwork` or `Business` on this page.
    pub primary_face_only: BTreeSet<PersonId>,
}

/// Puts a page into the answer, which has neither tracks nor sections yet, as
/// far as it fits. Portraits have the room that the entries leave.
pub fn fill(
    answer: &mut AlbumCredits,
    tracks: Vec<TrackId>,
    page: Page,
    portraits: &PersonPortraits,
) -> Result<Filled, crate::Error> {
    fill_to(answer, tracks, page, portraits, MAX_CREDITS_BYTES)
}

fn fill_to(
    answer: &mut AlbumCredits,
    tracks: Vec<TrackId>,
    page: Page,
    portraits: &PersonPortraits,
    most: usize,
) -> Result<Filled, crate::Error> {
    let mut filled = Filled::default();
    // Who each entry in the answer is, in order.
    let mut people = Vec::new();
    let first = page.first.into_iter().map(|section| (section, false));
    let secondary = page.later.into_iter().map(|section| (section, true));
    let sections: Vec<_> = first.chain(secondary).collect();
    let all: usize = sections.iter().map(|(of, _)| of.entries.len()).sum();
    let all = all + page.lead.len();
    // What the entries are about has to fit first. The count may have more
    // digits than now.
    let with_tracks = bytes(answer)? + bytes(&tracks)? + 10;
    let Some(mut left) = most.checked_sub(with_tracks) else {
        answer.more_entries = count(all);
        return Ok(filled);
    };
    // Track which people appear in any non-business/non-artwork heading on the page.
    let mut has_creative_role = BTreeSet::new();
    // Adds as many of these as fit, where the first takes `around` more.
    let mut add = |entries: Vec<Entry>, mut around: usize, is_creative: bool| {
        let mut added = Vec::new();
        for of in entries {
            let (releases, person) = (of.releases.clone(), person_in(&of));
            let entry = entry(of);
            let more = std::mem::take(&mut around) + bytes(&entry)? + 1;
            // No smaller one after the first that is too much takes its place.
            left = left.saturating_sub(more);
            if left == 0 {
                break;
            }
            has_creative_role.extend(person.filter(|_| is_creative));
            added.push(entry);
            people.push(person);
            filled.from.extend(releases);
        }
        Ok::<_, crate::Error>((added, left == 0))
    };
    let (lead, mut is_full) = add(page.lead, LEAD_FIELD.len(), true)?;
    answer.lead = lead;
    for (Section { heading, entries }, secondary) in sections {
        if is_full {
            break;
        }
        let is_creative = !matches!(heading, Heading::Artwork | Heading::Business);
        let mut section = CreditSection {
            heading: heading_of(heading),
            secondary,
            entries: Vec::new(),
        };
        let around = bytes(&section)? + 1;
        (section.entries, is_full) = add(entries, around, is_creative)?;
        if !section.entries.is_empty() {
            answer.sections.push(section);
        }
    }
    let listed = people.len();
    answer.more_entries = count(all - listed);
    if listed > 0 {
        answer.track_ids = tracks;
    }
    let sections = answer.sections.iter_mut().flat_map(|of| &mut of.entries);
    let entries = answer.lead.iter_mut().chain(sections);
    for (entry, person) in entries.zip(people) {
        let Some(person) = person else { continue };
        if portraits.suppressed.contains(&person) {
            continue;
        }
        let Some((art, source)) = portraits.shown.get(&person) else {
            if !filled.without_portrait.contains(&person) {
                filled.without_portrait.push(person);
            }
            if matches!(person, PersonId::Discogs(_)) && !has_creative_role.contains(&person) {
                filled.primary_face_only.insert(person);
            }
            continue;
        };
        let art = ImageId::from(*art);
        let sources = &mut answer.portrait_sources;
        let mut more = IMAGE_FIELD.len() + bytes(&art)?;
        // One that asks for no credit is not named.
        let source = Some(source).filter(|of| of.credit.is_some());
        let new = source.filter(|of| !sources.contains(of));
        if let Some(source) = source {
            more += SOURCE_FIELD.len() + bytes(source)?;
        }
        if let Some(new) = new {
            more += bytes(new)? + 1;
            more += if sources.is_empty() {
                SOURCES_FIELD.len()
            } else {
                0
            };
        }
        // One that does not fit is left out, and the entry stays.
        let Some(rest) = left.checked_sub(more) else {
            continue;
        };
        left = rest;
        entry.image_id = Some(art);
        entry.portrait_source = source.cloned();
        sources.extend(new.cloned());
    }
    Ok(filled)
}

/// What those who lead add to the answer besides themselves.
const LEAD_FIELD: &str = r#","lead":[]"#;

/// What a portrait adds to an entry besides its ID.
const IMAGE_FIELD: &str = r#","imageId":"#;

/// What the source of a portrait adds to an entry besides itself.
const SOURCE_FIELD: &str = r#","portraitSource":"#;

/// What the first source of a portrait adds to the answer besides itself.
const SOURCES_FIELD: &str = r#","portraitSources":[]"#;

/// How many bytes this takes on the wire.
fn bytes(of: &impl Serialize) -> Result<usize, crate::Error> {
    Ok(serde_json::to_vec(of)?.len())
}

fn entry(of: Entry) -> CreditEntry {
    let more_roles = of.roles.len().saturating_sub(MAX_ENTRY_ROLES);
    CreditEntry {
        name: shortened(of.name),
        tracks: spans(&of.tracks),
        roles: of
            .roles
            .into_iter()
            .take(MAX_ENTRY_ROLES)
            .map(role)
            .collect(),
        more_roles: count(more_roles),
        image_id: None,
        portrait_source: None,
        same_name: of.same_name,
        band_member: of.band_member,
    }
}

fn role(of: EntryRole) -> CreditRole {
    CreditRole {
        text: shortened(of.text),
        tracks: spans(&of.tracks),
        implied: of.implied,
    }
}

fn heading_of(heading: Heading) -> CreditHeading {
    match heading {
        Heading::Performers => CreditHeading::Performers,
        Heading::Writing => CreditHeading::Writing,
        Heading::ProductionAndSound => CreditHeading::ProductionAndSound,
        Heading::Assistants => CreditHeading::Assistants,
        Heading::Artwork => CreditHeading::Artwork,
        Heading::Business => CreditHeading::Business,
        Heading::Pressing => CreditHeading::Pressing,
    }
}

/// These places, with those next to one another together.
fn spans(tracks: &BTreeSet<usize>) -> Vec<TrackSpan> {
    let mut spans: Vec<TrackSpan> = Vec::new();
    for track in tracks.iter().copied().map(count) {
        match spans.last_mut() {
            Some(span) if span.last.checked_add(1) == Some(track) => span.last = track,
            _ => spans.push(TrackSpan {
                first: track,
                last: track,
            }),
        }
    }
    spans
}

fn count(many: usize) -> u32 {
    u32::try_from(many).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use ritornel_contract::ArtworkSource;

    use super::*;
    use crate::Id;

    /// Somebody by number, with this many roles.
    fn person(number: usize, name: &str, roles: usize) -> Entry {
        let tracks = BTreeSet::from([0, 1, 2, 5, 7, 8]);
        Entry {
            keys: vec![Key::Name(number.to_string())],
            name: name.to_owned(),
            roles: (0..roles)
                .map(|role| EntryRole {
                    text: format!("Role {role}"),
                    tracks: tracks.clone(),
                    basis: BTreeSet::new(),
                    implied: role == 1,
                })
                .collect(),
            tracks,
            same_name: false,
            placeholder: false,
            is_company: false,
            band_member: false,
            releases: BTreeSet::from([release_of(number)]),
        }
    }

    fn release_of(number: usize) -> Identifier {
        Identifier {
            scheme: "tin:release".to_owned(),
            value: number.to_string(),
        }
    }

    fn page(performers: Vec<Entry>, artwork: Vec<Entry>) -> Page {
        let section = |heading, entries| Section { heading, entries };
        Page {
            tracks: 9,
            lead: Vec::new(),
            first: vec![section(Heading::Performers, performers)],
            later: vec![section(Heading::Artwork, artwork)],
        }
    }

    fn track_ids(many: usize) -> Vec<TrackId> {
        (0..many)
            .map(|at| Id::from_bytes((at as u128).to_be_bytes()).into())
            .collect()
    }

    /// The answer for an album of this many tracks, in this many bytes.
    fn filled(page: Page, tracks: usize, most: usize) -> AlbumCredits {
        filled_from(page, tracks, most).0
    }

    /// It, and how many releases it is from.
    fn filled_from(page: Page, tracks: usize, most: usize) -> (AlbumCredits, usize) {
        let release = "release_00000000000070008000000000000001";
        let answer = serde_json::json!({
            "releaseId": release, "providers": [], "trackIds": [], "sections": [],
            "moreEntries": 0, "libraryRevision": 5,
            "identification": {"releaseId": release, "seen": "s", "outcome": "nothing",
                "tied": [], "decidedAtMs": 1, "dormantChoices": [],
                "moreDormantChoices": 0, "refusals": [], "moreRefusals": 0},
        });
        let mut answer: AlbumCredits = serde_json::from_value(answer).unwrap();
        let none = PersonPortraits::default();
        let filled = fill_to(&mut answer, track_ids(tracks), page, &none, most).unwrap();
        assert!(bytes(&answer).unwrap() <= most);
        (answer, filled.from.len())
    }

    /// How many entries each section has, and how many more there are.
    fn listed(answer: &AlbumCredits) -> (Vec<usize>, u32) {
        let sections = answer.sections.iter().map(|of| of.entries.len());
        (sections.collect(), answer.more_entries)
    }

    #[test]
    fn entry_has_its_tracks_in_spans() {
        let one = |number| vec![person(number, "Ada Quill", 1)];
        let answer = filled(page(one(1), one(2)), 9, MAX_CREDITS_BYTES);
        let [performers, artwork] = &answer.sections[..] else {
            panic!("{answer:?}");
        };
        assert_eq!((performers.secondary, artwork.secondary), (false, true));
        assert_eq!((answer.track_ids.len(), answer.more_entries), (9, 0));
        let entry = serde_json::to_value(&performers.entries[0]).unwrap();
        let tracks = serde_json::json!([
            {"first": 0, "last": 2}, {"first": 5, "last": 5}, {"first": 7, "last": 8},
        ]);
        let expected = serde_json::json!({
            "name": "Ada Quill", "tracks": tracks,
            "roles": [{"text": "Role 0", "tracks": tracks, "implied": false}],
            "moreRoles": 0,
        });
        assert_eq!(entry, expected);
    }

    #[test]
    fn names_and_roles_have_a_limit() {
        let mut long = person(1, &"N".repeat(300), 55);
        long.roles[0].text = "R".repeat(300);
        long.roles[1].text = "R".repeat(200);
        let answer = filled(page(vec![long], Vec::new()), 9, MAX_CREDITS_BYTES);
        let entry = &answer.sections[0].entries[0];
        assert_eq!((entry.roles.len(), entry.more_roles), (50, 5));
        for cut in [&entry.name, &entry.roles[0].text] {
            assert_eq!(cut.chars().count(), 200);
            assert!(cut.ends_with('\u{2026}'), "{cut}");
        }
        assert_eq!(entry.roles[1].text, "R".repeat(200));
        assert!(!entry.roles[0].implied && entry.roles[1].implied);
    }

    /// The last ones are left out, and none after the first that is too much
    /// is listed. No heading stands over nobody.
    #[test]
    fn answer_has_a_limit() {
        let people = |many: usize| -> Vec<Entry> {
            (0..many)
                .map(|number| person(number, "Ada Quill", 1))
                .collect()
        };
        let whole = || page(people(5), people(3));
        let size = |tracks| bytes(&filled(whole(), tracks, usize::MAX)).unwrap();
        // A few bytes are kept back, for commas and the digits of the count.
        assert_eq!(listed(&filled(whole(), 9, size(9) + 20)), (vec![5, 3], 0));
        let mut cuts = BTreeSet::new();
        for most in (500..size(9)).step_by(7) {
            let (answer, from) = filled_from(whole(), 9, most);
            let (sections, more) = listed(&answer);
            // Each of the five performers is of a release, and so are the artists.
            assert_eq!(from, sections.first().copied().unwrap_or_default());
            let all = sections.iter().sum::<usize>() + more as usize;
            assert_eq!((all, sections.contains(&0)), (8, false), "{most}");
            assert_eq!(answer.track_ids.is_empty(), sections.is_empty(), "{most}");
            cuts.insert(more);
        }
        assert_eq!(cuts, (1..=8).collect());

        let mut second = people(5);
        second[1].name = "N".repeat(150);
        // There is room for the third, and not for the second.
        let one = bytes(&filled(page(people(1), Vec::new()), 9, usize::MAX)).unwrap();
        let answer = filled(page(second, people(3)), 9, one + 250);
        assert_eq!(listed(&answer), (vec![1], 7));

        // The tracks alone are too much for any entry.
        let answer = filled(whole(), 20_000, MAX_CREDITS_BYTES);
        assert_eq!(listed(&answer), (Vec::new(), 8));
        assert_eq!(answer.track_ids, []);
    }

    /// Somebody with these IDs.
    fn known(ids: &[(&str, &str)]) -> Entry {
        let id = |(scheme, value): &(&str, &str)| {
            Key::Id(Identifier {
                scheme: (*scheme).to_owned(),
                value: (*value).to_owned(),
            })
        };
        Entry {
            keys: ids.iter().map(id).collect(),
            ..person(1, "Ada Quill", 1)
        }
    }

    const MBID: &str = "0000000a-0000-4000-8000-000000000000";

    fn musicbrainz(id: &str) -> PersonId {
        PersonId::MusicBrainz(id.parse().unwrap())
    }

    #[test]
    fn person_goes_by_a_whole_id_alone() {
        let mbid = Some(musicbrainz(MBID));
        let discogs = Some(PersonId::Discogs(72));
        let upper = MBID.to_uppercase();
        for (ids, is) in [
            (&[(ARTIST, MBID)][..], mbid),
            (&[(ARTIST, upper.as_str())], mbid),
            (&[(DISCOGS_ARTIST, "72")], discogs),
            // Nobody but their name says that the second is theirs.
            (&[(DISCOGS_ARTIST, "72"), (ARTIST, MBID)], mbid),
            (&[(ARTIST, "89ad4ac3-39f7-470e-963a-56509c546377")], None),
            (&[(ARTIST, "no ID")], None),
            (&[(DISCOGS_ARTIST, "72"), (ARTIST, "no ID")], None),
            (&[(ARTIST, "")], None),
            (&[(DISCOGS_ARTIST, "0")], None),
            (&[(DISCOGS_ARTIST, "+72")], None),
            (&[(DISCOGS_ARTIST, "7 2")], None),
            (&[("discogs:label", "72")], None),
            (&[], None),
        ] {
            assert_eq!(person_in(&known(ids)), is, "{ids:?}");
        }
        let entry = known(&[(ARTIST, MBID)]);
        let company = Entry {
            is_company: true,
            ..entry.clone()
        };
        let nobody = Entry {
            placeholder: true,
            ..entry
        };
        assert_eq!((person_in(&company), person_in(&nobody)), (None, None));
        assert_eq!(person_in(&person(1, "Ada Quill", 1)), None);
    }

    fn at_discogs(number: usize) -> Entry {
        Entry {
            keys: known(&[(DISCOGS_ARTIST, &number.to_string())]).keys,
            ..person(number, "Ada Quill", 1)
        }
    }

    /// The portraits of these people, those of odd numbers from one source.
    fn portraits(people: std::ops::Range<u64>) -> PersonPortraits {
        let portrait = |number: u64| {
            let source = if number % 2 == 1 { 1 } else { number };
            let source = ArtworkSource {
                source: "tin".to_owned(),
                credit: Some("Data by Tin".to_owned()),
                credit_url: Some(format!("https://tin.example/{source}")),
            };
            let art = Id::from_bytes(u128::from(number).to_be_bytes());
            (PersonId::Discogs(number), (art, source))
        };
        PersonPortraits {
            shown: people.map(portrait).collect(),
            ..PersonPortraits::default()
        }
    }

    #[test]
    fn portrait_goes_to_each_entry_of_a_person() {
        let people = || (1..=4).map(at_discogs).collect();
        let mut answer = filled(page(Vec::new(), Vec::new()), 9, MAX_CREDITS_BYTES);
        let page = page(people(), people());
        let portraits = portraits(1..4);
        let filled = fill(&mut answer, track_ids(9), page, &portraits).unwrap();
        // Once, though they are under two headings.
        assert_eq!(filled.without_portrait, [PersonId::Discogs(4)]);
        for section in &answer.sections {
            let shown = section.entries.iter().map(|of| of.image_id);
            let of = |number| Some(portraits.shown[&PersonId::Discogs(number)].0.into());
            let expected = [of(1), of(2), of(3), None];
            assert_eq!(shown.collect::<Vec<_>>(), expected);
        }
        // Each entry has its own, also where two are from one page.
        for entry in answer.sections.iter().flat_map(|of| &of.entries) {
            let own = entry.portrait_source.as_ref();
            assert_eq!(own.is_some(), entry.image_id.is_some());
            assert!(own.is_none_or(|own| answer.portrait_sources.contains(own)));
        }
        let links = answer.portrait_sources.iter();
        let links: Vec<_> = links.map(|of| of.credit_url.as_deref().unwrap()).collect();
        assert_eq!(links, ["https://tin.example/1", "https://tin.example/2"]);
    }

    /// It takes the room of its ID alone, to the byte.
    #[test]
    fn portrait_without_a_credit_names_no_source() {
        let people = || page((1..=2).map(at_discogs).collect(), Vec::new());
        let mut portraits = portraits(1..3);
        let (art, uncredited) = portraits.shown.get_mut(&PersonId::Discogs(1)).unwrap();
        (uncredited.credit, uncredited.credit_url) = (None, None);
        let art = ImageId::from(*art);
        let credited = portraits.shown[&PersonId::Discogs(2)].1.clone();
        let fill_to = |portraits: &PersonPortraits, most| {
            let mut answer = filled(page(Vec::new(), Vec::new()), 9, usize::MAX);
            fill_to(&mut answer, track_ids(9), people(), portraits, most).unwrap();
            answer
        };
        let both = fill_to(&portraits, usize::MAX);
        let entries = &both.sections[0].entries;
        assert_eq!(entries[0].image_id, Some(art));
        assert_eq!(entries[0].portrait_source, None);
        assert!(entries[1].image_id.is_some());
        assert_eq!(entries[1].portrait_source.as_ref(), Some(&credited));
        assert_eq!(both.portrait_sources, [credited]);

        portraits.shown.remove(&PersonId::Discogs(2));
        let shows = |most| fill_to(&portraits, most).sections[0].entries[0].image_id == Some(art);
        let least = (0..usize::MAX).find(|most| {
            let answer = fill_to(&portraits, *most);
            answer
                .sections
                .first()
                .is_some_and(|of| of.entries.len() == 2)
        });
        let more = IMAGE_FIELD.len() + bytes(&art).unwrap();
        // The last entry has to leave a byte, which the portrait may take.
        let least = least.unwrap() - 1 + more;
        assert!(shows(least) && !shows(least - 1));
    }

    /// Those who lead go first, and count as all others do.
    #[test]
    fn lead_is_within_the_limit() {
        let people = || Page {
            lead: (1..=3).map(at_discogs).collect(),
            ..page((4..=6).map(at_discogs).collect(), Vec::new())
        };
        let portraits = portraits(1..7);
        let fill = |most| {
            let mut answer = filled(page(Vec::new(), Vec::new()), 9, usize::MAX);
            let filled = fill_to(&mut answer, track_ids(9), people(), &portraits, most).unwrap();
            assert!(bytes(&answer).unwrap() <= most, "{most}");
            (answer, filled)
        };
        let (whole, _) = fill(usize::MAX);
        let shown = |of: &[CreditEntry]| of.iter().filter(|of| of.image_id.is_some()).count();
        assert_eq!(
            (shown(&whole.lead), shown(&whole.sections[0].entries)),
            (3, 3)
        );
        let mut counts = BTreeSet::new();
        for most in (400..bytes(&whole).unwrap() + 20).step_by(3) {
            let (answer, filled) = fill(most);
            let (sections, more) = listed(&answer);
            let under: usize = sections.iter().sum();
            assert_eq!(answer.lead.len() + under + more as usize, 6, "{most}");
            assert!(under == 0 || answer.lead.len() == 3, "{most}");
            assert_eq!(filled.from.len(), 6 - more as usize, "{most}");
            assert_eq!(
                answer.track_ids.is_empty(),
                answer.lead.is_empty(),
                "{most}"
            );
            counts.insert(more);
        }
        assert_eq!(counts, (0..=6).collect());
    }

    #[test]
    fn marks_of_an_entry_are_on_the_wire() {
        let mut ada = person(1, "Ada Quill", 1);
        (ada.same_name, ada.band_member) = (true, true);
        let answer = filled(
            page(vec![ada, person(2, "Bo", 1)], Vec::new()),
            9,
            usize::MAX,
        );
        let marks = answer.sections[0].entries.iter();
        let marks: Vec<_> = marks.map(|of| (of.same_name, of.band_member)).collect();
        assert_eq!(marks, [(true, true), (false, false)]);
    }

    /// An edition with these labels, each a name and a number, and this genre.
    fn labelled(id: &str, title: &str, labels: &[(&str, &str)], genre: &str) -> ReleaseCredits {
        let label = |(name, number): &(&str, &str)| ritornel_source::Label {
            name: (*name).to_owned(),
            catalogue_number: (*number).to_owned(),
        };
        ReleaseCredits {
            edition: ExternalId::new("discogs:release", id),
            album: None,
            title: "Tin Weather".to_owned(),
            album_title: None,
            version_notes: Vec::new(),
            disambiguation: None,
            artists: Vec::new(),
            album_artists: Vec::new(),
            pressing: ritornel_source::Pressing::default(),
            tracks: vec![ritornel_source::Track {
                title: title.to_owned(),
                length: None,
                kind: ritornel_source::TrackKind::Ordinary,
                recording: None,
            }],
            disc_tracks: Vec::new(),
            credits: Vec::new(),
            links: Vec::new(),
            details: ritornel_source::Details {
                labels: labels.iter().map(label).collect(),
                genres: [genre]
                    .iter()
                    .filter(|of| !of.is_empty())
                    .map(|of| (*of).to_owned())
                    .collect(),
                ..ritornel_source::Details::default()
            },
        }
    }

    #[test]
    fn details_are_from_the_linked_edition_first() {
        let mut counted = Counted {
            editions: vec![
                labelled("1", "Low Sun", &[("Low Tide", "LT 1")], "Rock"),
                labelled(
                    "2",
                    "Low Sun",
                    &[
                        ("Fern Depot", "FD 12"),
                        ("Fern Depot", "FD 12"),
                        ("Fern Depot", "none"),
                    ],
                    "",
                ),
            ],
            linked: Some(1),
            ..Counted::default()
        };
        let told = |counted: &Counted, titles: &[&str]| {
            let (details, from) = counted.details(titles)?;
            let labels = details.labels.into_iter();
            let labels: Vec<_> = labels.map(|of| (of.name, of.catalogue_number)).collect();
            let from: Vec<_> = from.into_iter().map(|of| of.value).collect();
            Some((labels, details.genres, from.join(" ")))
        };
        let named = |name: &str, number: Option<&str>| (name.to_owned(), number.map(str::to_owned));
        let fern = vec![
            named("Fern Depot", Some("FD 12")),
            named("Fern Depot", None),
        ];
        // The genre is from the first of the others that has one.
        let expected = (fern.clone(), vec!["Rock".to_owned()], "1 2".to_owned());
        assert_eq!(told(&counted, &["Low Sun"]), Some(expected));
        // Other tracks than the album's only matter for an edition that is not linked.
        assert_eq!(
            told(&counted, &["Relay", "Low Sun"]),
            Some((fern, vec![], "2".to_owned()))
        );
        counted.linked = None;
        assert_eq!(told(&counted, &["Relay", "Low Sun"]), None);
        let low = vec![named("Low Tide", Some("LT 1"))];
        let expected = (low, vec!["Rock".to_owned()], "1".to_owned());
        assert_eq!(told(&counted, &["Low Sun"]), Some(expected));
    }

    #[test]
    fn details_are_each_once_as_they_are_shown() {
        let long = |end: &str| format!("{}{end}", "G".repeat(200));
        let mut blank = labelled("1", "Low Sun", &[(" ", "LT 1")], " ");
        blank.details.styles = vec![String::new()];
        let mut full = labelled("2", "Low Sun", &[("Low Tide", "LT 1")], "");
        full.details.genres = vec![long("a"), long("b")];
        let counted = Counted {
            editions: vec![blank, full],
            ..Counted::default()
        };
        let (details, from) = counted.details(&["Low Sun"]).unwrap();
        assert_eq!((details.labels.len(), details.genres.len()), (1, 1));
        let from: Vec<_> = from.into_iter().map(|of| of.value).collect();
        assert_eq!(from, ["2"]);
    }

    #[test]
    fn work_on_a_pressing_is_that_of_the_own_edition() {
        let noted = |id: &str, name: &str| {
            let mut release = labelled(id, "Low Sun", &[], "");
            release.credits = vec![ritornel_source::Credit {
                contributor: ritornel_source::Contributor {
                    name: name.to_owned(),
                    own_name: None,
                    ids: Vec::new(),
                    placeholder: false,
                },
                class: class::PRESSING.to_owned(),
                role: ritornel_source::Role {
                    name: "Liner Notes".to_owned(),
                    qualifiers: Vec::new(),
                },
                scope: ritornel_source::Scope::Album,
            }];
            release
        };
        let named = |counted: &Counted, titles: &[&str]| -> Vec<String> {
            let merged = counted.merged(titles, &[]);
            let words = Words::default();
            let page = merged.page(titles, &words, &BandLineup::default(), &Signals::new());
            let sections = page.later.into_iter().inspect(|of| {
                assert_eq!(of.heading, Heading::Pressing);
            });
            sections
                .flat_map(|of| of.entries)
                .map(|of| of.name)
                .collect()
        };
        let names = |counted: &Counted| named(counted, &["Low Sun"]);
        let mut counted = Counted {
            editions: vec![noted("1", "Ada"), noted("2", "Bo")],
            ..Counted::default()
        };
        // The files may have a track more than the editions.
        let longer = |counted: &Counted| named(counted, &["Low Sun", "Relay"]);
        // Nothing says which of them it is, so they vote.
        assert_eq!(names(&counted), ["Ada", "Bo"]);
        assert_eq!(longer(&counted), [""; 0]);
        counted.linked = Some(1);
        assert_eq!(longer(&counted), ["Bo"]);
        assert_eq!(names(&counted), ["Bo"]);
        let mut matched = noted("9", "Cy");
        matched.edition.scheme = "musicbrainz:release".to_owned();
        counted.release = Some(matched);
        assert_eq!(names(&counted), ["Bo", "Cy"]);
        assert_eq!(longer(&counted), ["Bo", "Cy"]);
        // One that names nobody leaves it to the others.
        counted.release.as_mut().unwrap().credits.clear();
        counted.editions[1].credits.clear();
        assert_eq!(names(&counted), ["Ada"]);
    }

    /// The matched release is among the editions for its pressing alone.
    #[test]
    fn matched_pressing_does_not_decide_whether_an_edition_matches() {
        let credited = |id: &str, name: &str, classes: &[&str]| {
            let mut release = labelled(id, "Low Sun", &[], "");
            let credit = |class: &&str| ritornel_source::Credit {
                contributor: ritornel_source::Contributor {
                    name: name.to_owned(),
                    own_name: None,
                    ids: Vec::new(),
                    placeholder: false,
                },
                class: (*class).to_owned(),
                role: ritornel_source::Role {
                    name: "Work".to_owned(),
                    qualifiers: Vec::new(),
                },
                scope: ritornel_source::Scope::Album,
            };
            release.credits = classes.iter().map(credit).collect();
            release
        };
        let mastered = |counted: &Counted, titles: &[&str]| -> Vec<String> {
            let credits = counted.merged(titles, &[]).credits;
            let people = credits.get(class::MASTERING).into_iter().flatten();
            people.map(|of| of.name.clone()).collect()
        };
        let bonus = |id: &str| {
            let mut release = credited(id, "Ada", &[class::MASTERING]);
            release.tracks.extend(labelled(id, "Relay", &[], "").tracks);
            release
        };
        let mut matched = credited("9", "Cy", &[class::PRESSING]);
        matched.edition.scheme = "musicbrainz:release".to_owned();
        let mut counted = Counted {
            release: Some(matched),
            editions: vec![bonus("1"), bonus("2")],
            ..Counted::default()
        };
        // It has the tracks of the album, and no edition does.
        assert_eq!(mastered(&counted, &["Low Sun"]), ["Ada"]);
        // It is no edition where there are none, whatever its tracks are.
        counted.editions.clear();
        let release = counted.release.as_mut().unwrap();
        let mastering = credited("9", "Cy", &[class::MASTERING]).credits;
        release.credits.extend(mastering);
        assert_eq!(mastered(&counted, &["Low Sun"]), [""; 0]);
        assert_eq!(mastered(&counted, &["Low Sun", "Relay"]), [""; 0]);
    }

    #[test]
    fn album_is_of_the_first_year_that_anybody_gives() {
        let of = |year| {
            let mut release = labelled("1", "Low Sun", &[], "");
            release.pressing.year = year;
            release
        };
        let counted = Counted {
            release: Some(of(Some(2009))),
            editions: vec![of(None), of(Some(1987))],
            ..Counted::default()
        };
        assert_eq!(counted.first_year(None), Some(1987));
        assert_eq!(counted.first_year(Some(1986)), Some(1986));
        assert_eq!(counted.first_year(Some(2011)), Some(1987));
        assert_eq!(Counted::default().first_year(None), None);
    }

    /// No entry is left out for a portrait, and what is there is within the limit.
    #[test]
    fn portraits_have_the_room_that_entries_leave() {
        let people = || page((1..=6).map(at_discogs).collect(), Vec::new());
        let without = |most| filled(people(), 9, most);
        let whole = bytes(&without(usize::MAX)).unwrap();
        let portraits = portraits(1..7);
        let mut counts = BTreeSet::new();
        for most in (whole - 200)..(whole + 2_000) {
            let mut answer = filled(page(Vec::new(), Vec::new()), 9, usize::MAX);
            fill_to(&mut answer, track_ids(9), people(), &portraits, most).unwrap();
            assert!(bytes(&answer).unwrap() <= most, "{most}");
            assert_eq!(listed(&answer), listed(&without(most)), "{most}");
            let entries = answer.sections.iter().flat_map(|of| &of.entries);
            let shown = entries.filter(|of| of.image_id.is_some()).count();
            assert_eq!(shown == 0, answer.portrait_sources.is_empty(), "{most}");
            counts.insert(shown);
        }
        assert_eq!((counts.first(), counts.last()), (Some(&0), Some(&6)));
    }
}
